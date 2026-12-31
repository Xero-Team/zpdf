use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "zpdf-cli-safety-{tag}-{}-{}-{}",
            std::process::id(),
            TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_text_pdf(pages: usize, lines_per_page: usize) -> Vec<u8> {
    let mut b = zpdf_writer::DocumentBuilder::new();
    for p in 0..pages {
        let page = b.add_page(400.0, 600.0);
        for line in 0..lines_per_page {
            let y = 560.0 - (line as f64) * 14.0;
            let text = format!(
                "Page {} line {} — zpdf CLI safety and broken-pipe regression test payload",
                p + 1,
                line + 1
            );
            b.add_text(page, &text, 20.0, y, "Helvetica", 10.0, (0.0, 0.0, 0.0))
                .unwrap();
        }
    }
    b.build().unwrap()
}

/// Minimal 1-page PDF containing one 2x2 RGB image XObject so `convert --mode rich`
/// emits `*_assets/page-0001-image-001.png`.
fn make_pdf_with_image() -> Vec<u8> {
    let img_bytes: Vec<u8> = vec![
        255, 0, 0, // red
        0, 255, 0, // green
        0, 0, 255, // blue
        255, 255, 0, // yellow
    ];
    let content = b"q 40 0 0 40 20 20 cm /Im1 Do Q BT /F1 12 Tf 20 80 Td (Hello) Tj ET";
    let objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 120 120] \
          /Resources << /Font << /F1 6 0 R >> /XObject << /Im1 5 0 R >> >> \
          /Contents 4 0 R >>"
            .to_vec(),
        {
            let mut s = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
            s.extend_from_slice(content);
            s.extend_from_slice(b"\nendstream");
            s
        },
        {
            let mut s = format!(
                "<< /Type /XObject /Subtype /Image /Width 2 /Height 2 \
                 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>\nstream\n",
                img_bytes.len()
            )
            .into_bytes();
            s.extend_from_slice(&img_bytes);
            s.extend_from_slice(b"\nendstream");
            s
        },
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ];
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref = pdf.len();
    pdf.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for off in offsets {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Root 1 0 R /Size {} >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

/// Minimal 1-page PDF containing one embedded file in `/Names /EmbeddedFiles`.
fn make_pdf_with_attachment(name: &str, payload: &[u8]) -> Vec<u8> {
    let objects: Vec<Vec<u8>> = vec![
        format!(
            "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles << /Names [({name}) 4 0 R] >> >> >>"
        )
        .into_bytes(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_vec(),
        format!("<< /Type /Filespec /F ({name}) /UF ({name}) /EF << /F 5 0 R /UF 5 0 R >> >>")
            .into_bytes(),
        {
            let mut s = format!(
                "<< /Type /EmbeddedFile /Length {} >>\nstream\n",
                payload.len()
            )
            .into_bytes();
            s.extend_from_slice(payload);
            s.extend_from_slice(b"\nendstream");
            s
        },
    ];
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref = pdf.len();
    pdf.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for off in offsets {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Root 1 0 R /Size {} >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

fn zpdf() -> Command {
    Command::new(env!("CARGO_BIN_EXE_zpdf"))
}

#[test]
fn same_file_aliases_are_rejected_across_commands() {
    let dir = TempDir::new("same-file");
    let input = dir.path().join("in.pdf");
    let second = dir.path().join("other.pdf");
    let orig = make_text_pdf(2, 1);
    fs::write(&input, &orig).unwrap();
    fs::write(&second, make_text_pdf(1, 1)).unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();

    let mut aliases: Vec<String> = vec!["./in.pdf".into(), "sub/../in.pdf".into()];

    #[cfg(unix)]
    {
        let sym = dir.path().join("link.pdf");
        std::os::unix::fs::symlink(&input, &sym).unwrap();
        aliases.push("link.pdf".into());

        let hard = dir.path().join("hard.pdf");
        fs::hard_link(&input, &hard).unwrap();
        aliases.push("hard.pdf".into());
    }

    for alias in &aliases {
        let cases: Vec<Vec<&str>> = vec![
            vec!["set-meta", "in.pdf", "--title", "x", "-o", alias],
            vec!["optimize", "in.pdf", "-o", alias],
            vec!["merge", "in.pdf", "other.pdf", "-o", alias],
            vec!["merge", "other.pdf", "in.pdf", "-o", alias],
            vec!["split", "in.pdf", "--pages", "1", "-o", alias],
            vec!["pages", "in.pdf", "--rotate", "1:90", "-o", alias],
            vec!["convert", "in.pdf", "-o", alias],
            vec!["export-svg", "in.pdf", "-o", alias],
            vec!["export-pptx", "in.pdf", "-o", alias],
            #[cfg(feature = "cpu")]
            vec!["render", "in.pdf", "--dpi", "72", "-o", alias],
        ];

        for args in cases {
            let res = zpdf().current_dir(dir.path()).args(&args).output().unwrap();
            assert!(
                !res.status.success(),
                "expected failure for {args:?}, got success"
            );
            let stderr = String::from_utf8_lossy(&res.stderr).to_ascii_lowercase();
            assert!(
                stderr.contains("differ"),
                "expected same-file rejection message for {args:?}, got: {stderr}"
            );
            assert_eq!(
                fs::read(&input).unwrap(),
                orig,
                "input modified by {args:?}"
            );
        }
    }

    // Even with --force, a derived per-page split path that symlinks to the
    // input PDF must still be refused.
    #[cfg(unix)]
    {
        let trap = dir.path().join("in-1.pdf");
        std::os::unix::fs::symlink(&input, &trap).unwrap();
        let res = zpdf()
            .current_dir(dir.path())
            .args(["split", "in.pdf", "--force"])
            .output()
            .unwrap();
        assert!(!res.status.success(), "split must refuse symlink to input");
        assert_eq!(fs::read(&input).unwrap(), orig);
        assert!(
            !dir.path().join("in-2.pdf").exists(),
            "split should fail upfront before writing other pages"
        );
    }
}

#[test]
fn derived_output_paths_refuse_overwrite_without_force_and_succeed_with_force() {
    let dir = TempDir::new("derived-overwrite");
    let input = dir.path().join("doc.pdf");
    fs::write(&input, make_text_pdf(2, 2)).unwrap();

    // 1. split --pages 1 -> doc-split.pdf
    let split_one = dir.path().join("doc-split.pdf");
    fs::write(&split_one, b"keep-split").unwrap();
    let res = zpdf()
        .current_dir(dir.path())
        .args(["split", "doc.pdf", "--pages", "1"])
        .output()
        .unwrap();
    assert!(!res.status.success());
    assert!(String::from_utf8_lossy(&res.stderr).contains("--force"));
    assert_eq!(fs::read(&split_one).unwrap(), b"keep-split");

    let res = zpdf()
        .current_dir(dir.path())
        .args(["split", "doc.pdf", "--pages", "1", "--force"])
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(fs::read(&split_one).unwrap().starts_with(b"%PDF-"));

    // 2. split (per-page) -> doc-1.pdf, doc-2.pdf: pre-existing doc-2.pdf blocks before doc-1.pdf is written.
    let split_p1 = dir.path().join("doc-1.pdf");
    let split_p2 = dir.path().join("doc-2.pdf");
    fs::write(&split_p2, b"keep-page2").unwrap();
    let res = zpdf()
        .current_dir(dir.path())
        .args(["split", "doc.pdf"])
        .output()
        .unwrap();
    assert!(!res.status.success());
    assert!(String::from_utf8_lossy(&res.stderr).contains("--force"));
    assert_eq!(fs::read(&split_p2).unwrap(), b"keep-page2");
    assert!(
        !split_p1.exists(),
        "must not write page 1 when page 2 collides"
    );

    let res = zpdf()
        .current_dir(dir.path())
        .args(["split", "doc.pdf", "--force"])
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(fs::read(&split_p1).unwrap().starts_with(b"%PDF-"));
    assert!(fs::read(&split_p2).unwrap().starts_with(b"%PDF-"));

    // 3. convert (default doc.txt)
    let txt = dir.path().join("doc.txt");
    fs::write(&txt, b"keep-txt").unwrap();
    let res = zpdf()
        .current_dir(dir.path())
        .args(["convert", "doc.pdf"])
        .output()
        .unwrap();
    assert!(!res.status.success());
    assert!(String::from_utf8_lossy(&res.stderr).contains("--force"));
    assert_eq!(fs::read(&txt).unwrap(), b"keep-txt");

    let res = zpdf()
        .current_dir(dir.path())
        .args(["convert", "doc.pdf", "--force"])
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(fs::read_to_string(&txt).unwrap().contains("Page 1 line 1"));

    // 4. convert --mode rich derived asset *_assets/page-0001-image-001.png
    let img_pdf = dir.path().join("with_img.pdf");
    fs::write(&img_pdf, make_pdf_with_image()).unwrap();
    let md_out = dir.path().join("report.md");
    let assets_dir = dir.path().join("report_assets");
    fs::create_dir(&assets_dir).unwrap();
    let existing_asset = assets_dir.join("page-0001-image-001.png");
    fs::write(&existing_asset, b"keep-asset").unwrap();

    let res = zpdf()
        .current_dir(dir.path())
        .args([
            "convert",
            "with_img.pdf",
            "--mode",
            "rich",
            "-o",
            "report.md",
        ])
        .output()
        .unwrap();
    assert!(!res.status.success());
    assert!(String::from_utf8_lossy(&res.stderr).contains("--force"));
    assert_eq!(fs::read(&existing_asset).unwrap(), b"keep-asset");
    assert!(
        !md_out.exists(),
        "must not write report.md when asset collides"
    );

    let res = zpdf()
        .current_dir(dir.path())
        .args([
            "convert",
            "with_img.pdf",
            "--mode",
            "rich",
            "-o",
            "report.md",
            "--force",
        ])
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(fs::read(&existing_asset).unwrap().starts_with(b"\x89PNG"));
    assert!(md_out.exists());

    // 5. export-pptx (default doc.pptx)
    let pptx = dir.path().join("doc.pptx");
    fs::write(&pptx, b"keep-pptx").unwrap();
    let res = zpdf()
        .current_dir(dir.path())
        .args(["export-pptx", "doc.pdf"])
        .output()
        .unwrap();
    assert!(!res.status.success());
    assert!(String::from_utf8_lossy(&res.stderr).contains("--force"));
    assert_eq!(fs::read(&pptx).unwrap(), b"keep-pptx");

    let res = zpdf()
        .current_dir(dir.path())
        .args(["export-pptx", "doc.pdf", "--force"])
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(fs::read(&pptx).unwrap().starts_with(b"PK"));

    // 6. export-svg (default single doc.svg AND multi-page multi-p2.svg)
    let svg = dir.path().join("doc.svg");
    fs::write(&svg, b"keep-svg").unwrap();
    let res = zpdf()
        .current_dir(dir.path())
        .args(["export-svg", "doc.pdf"])
        .output()
        .unwrap();
    assert!(!res.status.success());
    assert!(String::from_utf8_lossy(&res.stderr).contains("--force"));
    assert_eq!(fs::read(&svg).unwrap(), b"keep-svg");

    let res = zpdf()
        .current_dir(dir.path())
        .args(["export-svg", "doc.pdf", "--force"])
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(fs::read_to_string(&svg).unwrap().contains("<svg"));

    let svg_p1 = dir.path().join("multi-p1.svg");
    let svg_p2 = dir.path().join("multi-p2.svg");
    fs::write(&svg_p2, b"keep-svg-p2").unwrap();
    let res = zpdf()
        .current_dir(dir.path())
        .args(["export-svg", "doc.pdf", "--all", "-o", "multi.svg"])
        .output()
        .unwrap();
    assert!(!res.status.success());
    assert!(String::from_utf8_lossy(&res.stderr).contains("--force"));
    assert_eq!(fs::read(&svg_p2).unwrap(), b"keep-svg-p2");
    assert!(!svg_p1.exists(), "must not write p1 when p2 collides");

    let res = zpdf()
        .current_dir(dir.path())
        .args([
            "export-svg",
            "doc.pdf",
            "--all",
            "-o",
            "multi.svg",
            "--force",
        ])
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(fs::read_to_string(&svg_p1).unwrap().contains("<svg"));
    assert!(fs::read_to_string(&svg_p2).unwrap().contains("<svg"));

    // 7. render (default output.png)
    #[cfg(feature = "cpu")]
    {
        let png = dir.path().join("output.png");
        fs::write(&png, b"keep-png").unwrap();
        let res = zpdf()
            .current_dir(dir.path())
            .args(["render", "doc.pdf", "--dpi", "72"])
            .output()
            .unwrap();
        assert!(!res.status.success());
        assert!(String::from_utf8_lossy(&res.stderr).contains("--force"));
        assert_eq!(fs::read(&png).unwrap(), b"keep-png");

        let res = zpdf()
            .current_dir(dir.path())
            .args(["render", "doc.pdf", "--dpi", "72", "--force"])
            .output()
            .unwrap();
        assert!(
            res.status.success(),
            "{}",
            String::from_utf8_lossy(&res.stderr)
        );
        assert!(fs::read(&png).unwrap().starts_with(b"\x89PNG"));
    }
}

#[test]
fn optimize_rejects_incomplete_encryption_options_before_writing() {
    let dir = TempDir::new("optimize-encryption");
    let input = dir.path().join("in.pdf");
    let output = dir.path().join("out.pdf");
    fs::write(&input, make_text_pdf(1, 0)).unwrap();
    let optimize = |args: &[&str]| {
        zpdf()
            .arg("optimize")
            .arg(&input)
            .arg("-o")
            .arg(&output)
            .args(args)
            .output()
            .unwrap()
    };
    fs::write(&output, b"keep").unwrap();
    for args in [
        &["--encrypt"][..],
        &["--encrypt", "aes256", "--user-password"],
        &["--encrypt", "aes256", "--owner-password"],
        &["--encrypt", "aes256", "--user-password", "--no-compress"],
        &["--user-password", "reader"],
        &["--owner-password", "owner"],
    ] {
        let result = optimize(args);
        assert_eq!(result.status.code(), Some(2), "{args:?}: {result:?}");
        assert_eq!(fs::read(&output).unwrap(), b"keep");
    }

    for (args, password) in [
        (
            &["--encrypt", "aes256", "--user-password", "reader"][..],
            "reader",
        ),
        (
            &[
                "--encrypt=aes256",
                "--user-password=-dash",
                "--owner-password=",
            ],
            "-dash",
        ),
    ] {
        let result = optimize(args);
        assert!(result.status.success(), "{result:?}");
        let bytes = fs::read(&output).unwrap();
        assert!(matches!(
            zpdf::PdfDocument::open(bytes.clone()),
            Err(zpdf::Error::PasswordRequired)
        ));
        assert!(
            zpdf::PdfDocument::open_with_password(bytes, password.as_bytes())
                .unwrap()
                .is_encrypted()
        );
    }
}

#[test]
fn atomic_write_preserves_existing_file_and_cleans_temp_on_failure() {
    let dir = TempDir::new("atomic-failure");
    let input = dir.path().join("in.pdf");
    fs::write(&input, make_text_pdf(10, 10)).unwrap();

    // Case 1: rename over an existing directory fails cleanly without leaving a temp file.
    let dir_target = dir.path().join("dest_is_dir");
    fs::create_dir(&dir_target).unwrap();
    let res = zpdf()
        .args(["optimize"])
        .arg(&input)
        .args(["--no-compress", "-o"])
        .arg(&dir_target)
        .output()
        .unwrap();
    assert!(!res.status.success());
    let leftover: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".zpdf-tmp-"))
        .collect();
    assert!(leftover.is_empty(), "leftover temp files: {leftover:?}");

    // Case 2 (Unix): file-size limit (RLIMIT_FSIZE / EFBIG) during write leaves
    // pre-existing destination intact and cleans up the temp file. Ignore
    // SIGXFSZ so the kernel returns EFBIG to write(2) rather than terminating
    // the process before Drop runs.
    #[cfg(unix)]
    {
        let existing = dir.path().join("existing.pdf");
        fs::write(&existing, b"original-destination-bytes").unwrap();
        let res = Command::new("sh")
            .args([
                "-c",
                "trap '' XFSZ && ulimit -f 1 && exec \"$1\" optimize \"$2\" --no-compress -o \"$3\"",
                "sh",
                env!("CARGO_BIN_EXE_zpdf"),
                input.to_str().unwrap(),
                existing.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            res.status.code(),
            Some(1),
            "expected exit 1 on EFBIG under ulimit -f 1, stderr: {}",
            String::from_utf8_lossy(&res.stderr)
        );
        assert_eq!(
            fs::read(&existing).unwrap(),
            b"original-destination-bytes",
            "existing destination must remain intact after failed atomic write"
        );
        let leftover: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".zpdf-tmp-"))
            .collect();
        assert!(leftover.is_empty(), "leftover temp files: {leftover:?}");
    }
}

#[test]
fn broken_stdout_pipe_exits_cleanly_and_split_writes_all_files() {
    let dir = TempDir::new("broken-pipe");
    let big = dir.path().join("big.pdf");
    // 40 pages x 15 lines produces well over the OS pipe buffer for `text --all`.
    fs::write(&big, make_text_pdf(40, 15)).unwrap();

    // 1. `zpdf text --all` with stdout closed after the first line exits 0 with no panic.
    let mut child = zpdf()
        .args(["text"])
        .arg(&big)
        .arg("--all")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut first_line = String::new();
    reader.read_line(&mut first_line).unwrap();
    assert!(!first_line.is_empty());
    drop(reader); // closes read end of stdout pipe -> EPIPE in child

    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
    assert!(!stderr.contains("Broken pipe"), "stderr: {stderr}");

    // 2. `zpdf info` with closed stdout exits 0 with no panic.
    let mut child = zpdf()
        .args(["info"])
        .arg(&big)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");

    // 3. `zpdf split` with stdout (and even stderr) closed still writes ALL output files.
    let split_pdf = dir.path().join("multi.pdf");
    let page_count = 20usize;
    fs::write(&split_pdf, make_text_pdf(page_count, 1)).unwrap();
    let split_dir = dir.path().join("split_out");
    fs::create_dir(&split_dir).unwrap();

    let mut child = zpdf()
        .args(["split"])
        .arg(&split_pdf)
        .args(["-o"])
        .arg(&split_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    drop(child.stderr.take());
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    for p in 1..=page_count {
        let out = split_dir.join(format!("multi-{p}.pdf"));
        assert!(out.exists(), "missing split output {}", out.display());
        assert!(fs::read(&out).unwrap().starts_with(b"%PDF-"));
    }

    // 4. `zpdf export-svg --all` with closed stdout/stderr still writes ALL SVG files.
    let svg_dir = dir.path().join("svg_out");
    fs::create_dir(&svg_dir).unwrap();
    let svg_base = svg_dir.join("page.svg");
    let svg_pages = 8usize;
    let svg_pdf = dir.path().join("svg_src.pdf");
    fs::write(&svg_pdf, make_text_pdf(svg_pages, 1)).unwrap();

    let mut child = zpdf()
        .args(["export-svg"])
        .arg(&svg_pdf)
        .args(["--all", "-o"])
        .arg(&svg_base)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    drop(child.stderr.take());
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    for p in 1..=svg_pages {
        let out = svg_dir.join(format!("page-p{p}.svg"));
        assert!(out.exists(), "missing svg output {}", out.display());
        assert!(fs::read_to_string(&out).unwrap().contains("<svg"));
    }

    // 5. `zpdf export-pptx --all` with closed stdout still writes the PPTX cleanly.
    let pptx_out = dir.path().join("out.pptx");
    let mut child = zpdf()
        .args(["export-pptx"])
        .arg(&svg_pdf)
        .args(["--all", "-o"])
        .arg(&pptx_out)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
    assert!(fs::read(&pptx_out).unwrap().starts_with(b"PK"));
}

#[test]
fn attachments_extract_flushes_listing_before_missing_match_exit_and_tolerates_broken_pipe() {
    let dir = TempDir::new("attachments-flush");
    let pdf_path = dir.path().join("attached.pdf");
    let payload = b"hello attachment payload\n";
    fs::write(&pdf_path, make_pdf_with_attachment("note.txt", payload)).unwrap();

    // 1. `--extract nonexistent` exits non-zero AND still emits the buffered
    // attachment listing to stdout before `process::exit(1)`.
    let miss_dir = dir.path().join("miss_out");
    let res = zpdf()
        .args(["attachments"])
        .arg(&pdf_path)
        .args(["--extract", "nonexistent", "--out-dir"])
        .arg(&miss_dir)
        .output()
        .unwrap();
    assert_eq!(
        res.status.code(),
        Some(1),
        "expected exit 1 for missing attachment, stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let stdout = String::from_utf8_lossy(&res.stdout);
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert!(
        stdout.contains("1 embedded/associated file(s):"),
        "expected listing header on stdout, got: {stdout:?}"
    );
    assert!(
        stdout.contains("note.txt"),
        "expected attachment entry on stdout, got: {stdout:?}"
    );
    assert!(
        stderr.contains("No attachment matched"),
        "expected unmatched diagnostic on stderr, got: {stderr:?}"
    );

    // 2. `--extract all` with stdout closed still extracts the file and exits 0.
    let ok_dir = dir.path().join("ok_out");
    let mut child = zpdf()
        .args(["attachments"])
        .arg(&pdf_path)
        .args(["--extract", "all", "--out-dir"])
        .arg(&ok_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
    assert_eq!(fs::read(ok_dir.join("note.txt")).unwrap(), payload);
}
