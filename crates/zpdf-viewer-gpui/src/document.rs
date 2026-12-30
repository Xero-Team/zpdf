use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::RenderImage;
use image::{Frame, RgbaImage};
use sha2::{Digest, Sha256};
use smallvec::SmallVec;
use thiserror::Error;
use zpdf::gpu::{GpuContext, WgpuRenderError, WgpuRenderer};
use zpdf::{InterpretedPage, PdfDocument, RenderBackend};
use zpdf_writer::IncrementalWriter;

use crate::save_temp::{CommitError, SaveTemp};

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSnapshot {
    len: u64,
    sha256: [u8; 32],
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

pub struct LoadedDocument {
    pub summary: DocumentSummary,
    pdf: PdfDocument,
    bytes: Arc<[u8]>,
    snapshot: FileSnapshot,
}

#[derive(Debug, Clone)]
pub struct DocumentSummary {
    pub path: PathBuf,
    pub version: (u8, u8),
    pub page_count: usize,
    pub pages: Vec<PageSummary>,
}

#[derive(Debug, Clone)]
pub struct PageSummary {
    pub index: usize,
    pub width: f64,
    pub height: f64,
    pub rotate: i32,
}

#[derive(Clone)]
pub struct PagePreview {
    pub image: Arc<RenderImage>,
    pub pixel_width: f32,
    pub pixel_height: f32,
}

#[derive(Debug, Error)]
pub enum DocumentError {
    #[error("failed to read {path}: {source}")]
    ReadFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to open PDF {path}: {source}")]
    OpenPdf {
        path: PathBuf,
        #[source]
        source: zpdf::Error,
    },
    #[error("PDF {path} contains no pages")]
    EmptyDocument { path: PathBuf },
    #[error("failed to read page {page} from {path}: {source}")]
    ReadPage {
        path: PathBuf,
        page: usize,
        #[source]
        source: zpdf::Error,
    },
    #[error("failed to read content stream for page {page} from {path}: {source}")]
    ReadPageContent {
        path: PathBuf,
        page: usize,
        #[source]
        source: zpdf::Error,
    },
    #[error("failed to rasterize page {page} from {path}: {source}")]
    RenderPage {
        path: PathBuf,
        page: usize,
        #[source]
        source: WgpuRenderError,
    },
    #[error("GPU rendering failed and CPU fallback failed for page {page} from {path}: {source}")]
    RenderPageCpu {
        path: PathBuf,
        page: usize,
        #[source]
        source: zpdf::cpu::CpuRenderError,
    },
    #[error("failed to build page image for page {page} from {path}")]
    BuildPageImage { path: PathBuf, page: usize },
}

#[derive(Debug, Error)]
pub enum SaveError {
    #[error("File changed on disk; reload before saving")]
    FileChangedOnDisk,
    #[error("failed to read {path}: {source}")]
    ReadFile {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to prepare PDF update: {0}")]
    Pdf(#[from] zpdf::Error),
    #[error("failed to write {path}: {source}")]
    WriteFile {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

#[cfg(unix)]
fn open_regular_file(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    // O_NONBLOCK avoids hanging if the path was replaced by a FIFO.
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_regular_file(path: &Path) -> io::Result<File> {
    File::open(path)
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn stream_sha256_bounded(
    reader: &mut impl Read,
    max_len: u64,
) -> io::Result<Option<(u64, [u8; 32])>> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    let mut total_read = 0u64;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if n == 0 {
            break;
        }
        total_read = total_read.saturating_add(n as u64);
        if total_read > max_len {
            return Ok(None);
        }
        hasher.update(&buf[..n]);
    }
    Ok(Some((total_read, hasher.finalize().into())))
}

fn read_file_with_snapshot(path: &Path) -> io::Result<(Arc<[u8]>, FileSnapshot)> {
    let mut file = open_regular_file(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }

    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    let sha256 = sha256_bytes(&data);
    let snapshot = FileSnapshot {
        len: data.len() as u64,
        sha256,
        #[cfg(unix)]
        dev: {
            use std::os::unix::fs::MetadataExt;
            metadata.dev()
        },
        #[cfg(unix)]
        ino: {
            use std::os::unix::fs::MetadataExt;
            metadata.ino()
        },
    };
    Ok((Arc::from(data), snapshot))
}

pub fn load_document(path: PathBuf) -> Result<LoadedDocument, DocumentError> {
    let (bytes, snapshot) =
        read_file_with_snapshot(&path).map_err(|source| DocumentError::ReadFile {
            path: path.clone(),
            source,
        })?;
    let pdf = PdfDocument::open(Arc::clone(&bytes)).map_err(|source| DocumentError::OpenPdf {
        path: path.clone(),
        source,
    })?;
    if pdf.page_count() == 0 {
        return Err(DocumentError::EmptyDocument { path });
    }

    let mut pages = Vec::with_capacity(pdf.page_count());
    for index in 0..pdf.page_count() {
        let page = pdf.page(index).map_err(|source| DocumentError::ReadPage {
            path: path.clone(),
            page: index + 1,
            source,
        })?;
        // Report the rendered (effective) page box so the sidebar/footer point
        // dimensions match what the viewer actually rasterizes; rotation is shown
        // separately, as page size is conventionally reported pre-rotation.
        let eb = page.effective_box_points();
        pages.push(PageSummary {
            index,
            width: eb.width(),
            height: eb.height(),
            rotate: page.rotate,
        });
    }

    Ok(LoadedDocument {
        summary: DocumentSummary {
            path,
            version: pdf.version(),
            page_count: pdf.page_count(),
            pages,
        },
        pdf,
        bytes,
        snapshot,
    })
}

impl LoadedDocument {
    pub fn document(&self) -> &PdfDocument {
        &self.pdf
    }

    pub fn shared_bytes(&self) -> Arc<[u8]> {
        Arc::clone(&self.bytes)
    }

    pub fn content_sha256(&self) -> [u8; 32] {
        self.snapshot.sha256
    }

    /// Re-reads the destination file on disk and confirms its identity, length,
    /// and SHA-256 digest still match the version loaded in memory.
    pub fn verify_unchanged_on_disk(&self) -> Result<(), SaveError> {
        let mut file = match open_regular_file(&self.summary.path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(SaveError::FileChangedOnDisk);
            }
            Err(source) => {
                return Err(SaveError::ReadFile {
                    path: self.summary.path.clone(),
                    source,
                });
            }
        };

        let metadata = file.metadata().map_err(|source| SaveError::ReadFile {
            path: self.summary.path.clone(),
            source,
        })?;
        if !metadata.is_file() {
            return Err(SaveError::FileChangedOnDisk);
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.dev() != self.snapshot.dev || metadata.ino() != self.snapshot.ino {
                return Err(SaveError::FileChangedOnDisk);
            }
        }

        if metadata.len() != self.snapshot.len {
            return Err(SaveError::FileChangedOnDisk);
        }

        let Some((total_read, digest)) = stream_sha256_bounded(&mut file, self.snapshot.len)
            .map_err(|source| SaveError::ReadFile {
                path: self.summary.path.clone(),
                source,
            })?
        else {
            return Err(SaveError::FileChangedOnDisk);
        };
        if total_read != self.snapshot.len || digest != self.snapshot.sha256 {
            return Err(SaveError::FileChangedOnDisk);
        }

        Ok(())
    }

    /// Builds an incremental update from the loaded bytes in memory (never from
    /// arbitrary changed bytes on disk) and commits it atomically only if the
    /// destination file still matches the loaded snapshot immediately before
    /// replacing it.
    pub fn save_incremental_update(
        &self,
        apply: impl FnOnce(&mut IncrementalWriter) -> zpdf::Result<()>,
    ) -> Result<(), SaveError> {
        self.verify_unchanged_on_disk()?;

        let mut writer = IncrementalWriter::from_shared(self.shared_bytes())?;
        apply(&mut writer)?;

        let mut temp_file =
            SaveTemp::new(&self.summary.path).map_err(|source| SaveError::WriteFile {
                path: self.summary.path.clone(),
                source,
            })?;
        writer
            .write(temp_file.file_mut())
            .map_err(|source| SaveError::WriteFile {
                path: self.summary.path.clone(),
                source,
            })?;
        temp_file
            .file_mut()
            .sync_all()
            .map_err(|source| SaveError::WriteFile {
                path: self.summary.path.clone(),
                source,
            })?;
        temp_file
            .commit_if(|| self.verify_unchanged_on_disk())
            .map_err(|err| match err {
                CommitError::Check(save_err) => save_err,
                CommitError::Io(source) => SaveError::WriteFile {
                    path: self.summary.path.clone(),
                    source,
                },
            })?;

        Ok(())
    }

    // Shared by preview rendering and headless tests. Reject known partial
    // pages before acquiring a GPU context or publishing an image.
    fn interpret_preview(&self, index: usize) -> Result<InterpretedPage, DocumentError> {
        let interpret = || {
            let page = zpdf::interpret_page(&self.pdf, index, Default::default())?;
            page.ensure_complete()?;
            Ok(page)
        };
        interpret().map_err(|source| DocumentError::ReadPageContent {
            path: self.summary.path.clone(),
            page: index + 1,
            source,
        })
    }

    pub fn render_page_preview(
        &self,
        index: usize,
        dpi: f32,
        context_slot: &mut Option<GpuContext>,
    ) -> Result<PagePreview, DocumentError> {
        let InterpretedPage {
            display_list,
            fonts,
            images,
            ..
        } = self.interpret_preview(index)?;

        let mut renderer = WgpuRenderer::new()
            .with_limits(self.pdf.file().limits())
            .with_fonts(&fonts)
            .with_images(&images);
        if let Some(context) = context_slot.take() {
            renderer = renderer.with_context(context);
        }

        let render_result = renderer.render_display_list(&display_list, dpi / 72.0);
        let context = renderer.take_context();
        let (width, height, data) = match render_result {
            Ok(texture) => {
                *context_slot = context;
                (texture.width, texture.height, texture.data)
            }
            Err(source) => {
                // Validation/size failures leave the device healthy. Poll,
                // readback, or uncaptured device errors may indicate loss, so
                // discard that context and recreate it on the next attempt.
                *context_slot = if matches!(
                    source,
                    WgpuRenderError::Unsupported(_)
                        | WgpuRenderError::InvalidPage(_)
                        | WgpuRenderError::NoActivePage
                ) {
                    context
                } else {
                    None
                };
                tracing::warn!(page = index + 1, error = %source, "GPU render failed; using CPU fallback");
                let page = zpdf::cpu::CpuRenderer::new()
                    .with_limits(self.pdf.file().limits())
                    .with_fonts(&fonts)
                    .with_images(&images)
                    .render_display_list(&display_list, dpi / 72.0)
                    .map_err(|source| DocumentError::RenderPageCpu {
                        path: self.summary.path.clone(),
                        page: index + 1,
                        source,
                    })?;
                (page.width, page.height, page.data)
            }
        };

        let image =
            render_image_from_rgba(width, height, data).ok_or(DocumentError::BuildPageImage {
                path: self.summary.path.clone(),
                page: index + 1,
            })?;

        Ok(PagePreview {
            image,
            pixel_width: width as f32,
            pixel_height: height as f32,
        })
    }
}

fn render_image_from_rgba(width: u32, height: u32, mut rgba: Vec<u8>) -> Option<Arc<RenderImage>> {
    // GPUI's RenderImage expects BGRA bytes for direct render data.
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }

    let buffer = RgbaImage::from_raw(width, height, rgba)?;
    let frame = Frame::new(buffer);
    Some(Arc::new(RenderImage::new(SmallVec::from_elem(frame, 1))))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use zpdf::{ObjectId, PdfDict, PdfName, PdfObject, Rect};
    use zpdf_writer::{AnnotationSpec, DocumentBuilder, IncrementalWriter};

    fn fixture(content: &[u8]) -> LoadedDocument {
        static NEXT_FIXTURE_ID: AtomicU64 = AtomicU64::new(0);

        let mut builder = DocumentBuilder::new();
        builder.add_page(120.0, 80.0);
        let mut writer = IncrementalWriter::new(builder.build().unwrap()).unwrap();
        writer
            .add_annotation(
                0,
                &AnnotationSpec::Square {
                    rect: Rect::new(40.0, 20.0, 80.0, 60.0),
                    color: (1.0, 0.0, 0.0),
                    interior: Some((1.0, 0.0, 0.0)),
                    width: 0.0,
                },
            )
            .unwrap();
        let mut group = PdfDict::new();
        group.insert(PdfName::new("Type"), PdfObject::Name(PdfName::new("OCG")));
        let (n, g) = writer.try_add_object(&PdfObject::Dict(group)).unwrap();
        let group = ObjectId(n, g as u16);
        let mut config = PdfDict::new();
        config.insert(
            PdfName::new("OFF"),
            PdfObject::Array(vec![PdfObject::Ref(group)]),
        );
        let mut oc = PdfDict::new();
        oc.insert(PdfName::new("D"), PdfObject::Dict(config));
        let root = writer.document().file().trailer.get_ref("Root").unwrap();
        let mut catalog = writer
            .resolve_current(root)
            .unwrap()
            .as_dict()
            .unwrap()
            .clone();
        catalog.insert(PdfName::new("OCProperties"), PdfObject::Dict(oc));
        writer.overwrite_object(root, PdfObject::Dict(catalog));
        let page = writer.document().page(0).unwrap();
        let mut page_dict = writer
            .resolve_current(page.id)
            .unwrap()
            .as_dict()
            .unwrap()
            .clone();
        let mut properties = PdfDict::new();
        properties.insert(PdfName::new("Layer"), PdfObject::Ref(group));
        let mut resources = PdfDict::new();
        resources.insert(PdfName::new("Properties"), PdfObject::Dict(properties));
        page_dict.insert(PdfName::new("Resources"), PdfObject::Dict(resources));
        page_dict.insert(PdfName::new("UserUnit"), PdfObject::Integer(2));
        page_dict.insert(PdfName::new("Rotate"), PdfObject::Integer(90));
        let (n, g) = writer.try_add_stream(&PdfDict::new(), content).unwrap();
        page_dict.insert(
            PdfName::new("Contents"),
            PdfObject::Ref(ObjectId(n, g as u16)),
        );
        writer.overwrite_object(page.id, PdfObject::Dict(page_dict));
        let mut bytes = std::io::Cursor::new(Vec::new());
        writer.write(&mut bytes).unwrap();
        // Clock resolution can give parallel tests the same timestamp on Windows.
        let path = std::env::temp_dir().join(format!(
            "zpdf-preview-{}-{}-{}.pdf",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, bytes.into_inner()).unwrap();
        let document = load_document(path.clone()).unwrap();
        std::fs::remove_file(path).unwrap();
        document
    }

    #[test]
    fn preview_honors_layers_annotations_rotation_and_user_units() {
        let doc = fixture(b"/OC /Layer BDC 0 0 1 rg 0 0 120 80 re f EMC");
        assert_eq!(
            (doc.summary.pages[0].width, doc.summary.pages[0].height),
            (240.0, 160.0)
        );
        let page = doc.interpret_preview(0).unwrap();
        let pixels = zpdf::cpu::CpuRenderer::new()
            .with_fonts(&page.fonts)
            .with_images(&page.images)
            .render_display_list(&page.display_list, 1.0)
            .unwrap();
        assert_eq!((pixels.width, pixels.height), (160, 240));
        let center = (120 * pixels.width as usize + 80) * 4;
        assert_eq!(&pixels.data[center..center + 4], &[255, 0, 0, 255]);
        assert_eq!(&pixels.data[..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn incomplete_preview_is_rejected_before_rendering() {
        let doc = fixture(b"/Missing Do");
        assert!(matches!(
            doc.interpret_preview(0),
            Err(DocumentError::ReadPageContent {
                source: zpdf::Error::IncompleteOutput(_),
                ..
            })
        ));
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "zpdf-doc-{label}-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn minimal_pdf(width: f64, height: f64) -> Vec<u8> {
        let mut builder = DocumentBuilder::new();
        builder.add_page(width, height);
        builder.build().unwrap()
    }

    #[test]
    fn save_incremental_update_rejects_file_modified_before_save() {
        let dir = TempDir::new("conflict-before");
        let path = dir.0.join("sample.pdf");
        let version_a = minimal_pdf(200.0, 200.0);
        let version_b = minimal_pdf(400.0, 300.0);
        std::fs::write(&path, &version_a).unwrap();

        let doc = load_document(path.clone()).unwrap();
        std::fs::write(&path, &version_b).unwrap();

        let err = doc
            .save_incremental_update(|writer| {
                writer.add_annotation(
                    0,
                    &AnnotationSpec::Square {
                        rect: Rect::new(10.0, 10.0, 50.0, 50.0),
                        color: (1.0, 0.0, 0.0),
                        interior: None,
                        width: 1.0,
                    },
                )?;
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(err, SaveError::FileChangedOnDisk));
        assert_eq!(std::fs::read(&path).unwrap(), version_b);
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn save_incremental_update_rejects_file_modified_before_commit() {
        let dir = TempDir::new("conflict-pre-commit");
        let path = dir.0.join("sample.pdf");
        let version_a = minimal_pdf(200.0, 200.0);
        let version_b = minimal_pdf(500.0, 400.0);
        std::fs::write(&path, &version_a).unwrap();

        let doc = load_document(path.clone()).unwrap();
        let path_for_race = path.clone();
        let bytes_for_race = version_b.clone();

        let err = doc
            .save_incremental_update(|writer| {
                writer.add_annotation(
                    0,
                    &AnnotationSpec::Square {
                        rect: Rect::new(10.0, 10.0, 50.0, 50.0),
                        color: (0.0, 0.5, 1.0),
                        interior: None,
                        width: 1.0,
                    },
                )?;
                // Simulate another process rewriting the file after writer prep
                // and before SaveTemp::commit_if renames the temp file.
                std::fs::write(&path_for_race, &bytes_for_race).unwrap();
                Ok(())
            })
            .unwrap_err();

        assert!(matches!(err, SaveError::FileChangedOnDisk));
        assert_eq!(std::fs::read(&path).unwrap(), version_b);
        assert_eq!(
            std::fs::read_dir(&dir.0).unwrap().count(),
            1,
            "temporary save file should be cleaned up on conflict"
        );
    }

    #[test]
    fn save_incremental_update_rejects_deleted_file() {
        let dir = TempDir::new("conflict-deleted");
        let path = dir.0.join("sample.pdf");
        std::fs::write(&path, minimal_pdf(200.0, 200.0)).unwrap();

        let doc = load_document(path.clone()).unwrap();
        std::fs::remove_file(&path).unwrap();

        let err = doc.save_incremental_update(|_| Ok(())).unwrap_err();
        assert!(matches!(err, SaveError::FileChangedOnDisk));
        assert!(!path.exists());
    }

    #[test]
    fn stream_sha256_bounded_retries_interrupted_reads() {
        struct InterruptedReader<'a> {
            chunks: &'a [io::Result<&'a [u8]>],
            idx: usize,
        }

        impl Read for InterruptedReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let Some(next) = self.chunks.get(self.idx) else {
                    return Ok(0);
                };
                self.idx += 1;
                match next {
                    Ok(bytes) => {
                        let n = bytes.len().min(buf.len());
                        buf[..n].copy_from_slice(&bytes[..n]);
                        Ok(n)
                    }
                    Err(err) => Err(io::Error::new(err.kind(), "simulated error")),
                }
            }
        }

        let chunks = [
            Err(io::Error::from(io::ErrorKind::Interrupted)),
            Ok(b"hello ".as_slice()),
            Err(io::Error::from(io::ErrorKind::Interrupted)),
            Ok(b"world".as_slice()),
            Err(io::Error::from(io::ErrorKind::Interrupted)),
        ];
        let mut reader = InterruptedReader {
            chunks: &chunks,
            idx: 0,
        };
        let (len, digest) = stream_sha256_bounded(&mut reader, 11).unwrap().unwrap();
        assert_eq!(len, 11);
        assert_eq!(digest, sha256_bytes(b"hello world"));

        // Exceeding max_len returns Ok(None) cleanly.
        let mut over_reader = InterruptedReader {
            chunks: &chunks,
            idx: 0,
        };
        assert_eq!(stream_sha256_bounded(&mut over_reader, 5).unwrap(), None);

        // Non-Interrupted I/O errors are propagated.
        let err_chunks = [
            Err(io::Error::from(io::ErrorKind::Interrupted)),
            Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        ];
        let mut err_reader = InterruptedReader {
            chunks: &err_chunks,
            idx: 0,
        };
        assert_eq!(
            stream_sha256_bounded(&mut err_reader, 16)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
