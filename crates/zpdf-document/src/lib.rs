pub mod annot_appearance;
pub mod annotation;
mod catalog;
pub mod destinations;
pub mod doc_info;
pub mod embedded_files;
pub mod font_loader;
pub mod forms;
pub mod ink;
pub mod measure;
mod obj_util;
pub mod optional_content;
pub mod outline;
pub mod output_intents;
pub mod page;
pub mod page_labels;
pub mod pdfa;
pub mod pdfua;
pub mod pdfx;
pub mod signature;
pub mod structure;
pub mod trust;
pub mod xmp;

pub use annotation::Annotation;
pub use catalog::{Catalog, PageTreeDiagnostics};
pub use destinations::{DestView, Destination};
pub use doc_info::DocInfo;
pub use embedded_files::{EmbeddedFile, EmbeddedSource};
pub use forms::{
    build_resources, escape_text, generate_widget_appearance, standard_font_dict,
    unicode_to_winansi, AcroForm, FieldKind, FieldValue, FormField, GeneratedAppearance,
    FF_READONLY,
};
pub use ink::{InkAnnotDict, InkAnnotationBuilder};
pub use measure::{GeographicCoordinateSystem, Measure};
pub use optional_content::OcConfig;
pub use outline::{OutlineItem, OutlineLimits};
pub use output_intents::OutputIntent;
pub use page::{PdfPage, ResourceDict};
pub use page_labels::{PageLabelStyle, PageLabels};
pub use signature::{ByteRangeCoverage, CryptoStatus, DigestStatus, RevocationStatus, Signature};
pub use structure::{StructElem, StructKid, StructRole, StructTree};
pub use xmp::XmpMetadata;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use zpdf_core::{Error, ObjectId, ParseLimits, PdfObject, Result};
use zpdf_font::{FontCache, FontCacheBudget, LoadedFont};
use zpdf_parser::PdfFile;

pub struct PdfDocument {
    file: PdfFile,
    catalog: Catalog,
    /// Lazily-parsed interactive form, shared across page-annotation calls so
    /// the field-tree walk runs at most once per document.
    acro_form: OnceLock<Option<AcroForm>>,
    /// Lazily-flattened named-destination map, shared across page-annotation
    /// calls so resolving link targets never re-walks the name tree per page —
    /// a full-document link scan stays O(pages × links + tree), not O(pages ×
    /// tree).
    named_dests: OnceLock<HashMap<Vec<u8>, PdfObject>>,
    /// Fonts parsed so far, keyed by the font dictionary's object id, shared by
    /// every page of this document — see [`Self::load_page_fonts`].
    ///
    /// Bounded by the same `max_font_cache_bytes` budget as a page cache: past
    /// it, further fonts are parsed per page as before, so a document with an
    /// unusual number of distinct fonts degrades to today's behaviour rather
    /// than growing without limit.
    shared_fonts: RefCell<SharedFonts>,
    font_provider: Option<Arc<zpdf_font::FontProvider>>,
}

/// One entry in [`SharedFonts`]: the parsed primary font, any load-time
/// embedded-font fallback diagnostics, an optional paired companion
/// (`EmbeddedOriginal` for a substitute primary), and an optional lightweight
/// descriptor-substitute recipe when an embedded font program was kept as the
/// primary face.
#[doc(hidden)]
pub type SharedFontEntry = (
    Arc<LoadedFont>,
    zpdf_core::ProcessingDiagnostics,
    Option<Arc<LoadedFont>>,
    Option<Arc<zpdf_font::DescriptorSubstituteSpec>>,
);

/// Fonts parsed so far by one document, with the byte total the budget is
/// checked against.
#[derive(Default)]
pub(crate) struct SharedFonts {
    fonts: HashMap<ObjectId, SharedFontEntry>,
    budget: FontCacheBudget,
    generation: Option<u64>,
}

impl SharedFonts {
    /// Keep clean embedded programs while allowing newly registered substitutes
    /// to replace previous matches, placeholders, or partially readable fallback
    /// entries. Existing page caches keep their own Arc references and remain
    /// valid snapshots.
    pub(crate) fn refresh_provider(&mut self, generation: Option<u64>) {
        if self.generation != generation {
            self.fonts.retain(|_, (font, diag, comp, _)| {
                !font.is_substitute && font.has_font_data() && diag.is_empty() && comp.is_none()
            });
            let mut budget = FontCacheBudget::default();
            self.fonts.retain(|_, (font, _, _, spec)| {
                budget.try_admit_with_spec(&[font], spec.as_ref(), u64::MAX)
            });
            self.budget = budget;
            self.generation = generation;
        }
    }
    /// The font parsed for `id` by an earlier page of this document, if it was
    /// retained, together with any embedded-font fallback diagnostics, paired
    /// companion, and descriptor-substitute specification.
    pub(crate) fn get(&self, id: ObjectId) -> Option<SharedFontEntry> {
        self.fonts.get(&id).map(|(font, diag, comp, desc_spec)| {
            (
                Arc::clone(font),
                *diag,
                comp.as_ref().map(Arc::clone),
                desc_spec.as_ref().map(Arc::clone),
            )
        })
    }

    /// Retain `font` for the rest of the document when the shared budget allows,
    /// and return it either way — wrapped in an `Arc` so the caller's page cache
    /// can hold it too.
    pub(crate) fn admit(
        &mut self,
        id: ObjectId,
        font: LoadedFont,
        diagnostics: zpdf_core::ProcessingDiagnostics,
        embedded_companion: Option<LoadedFont>,
        descriptor_spec: Option<Arc<zpdf_font::DescriptorSubstituteSpec>>,
        max_bytes: u64,
    ) -> SharedFontEntry {
        if let Some(existing) = self.get(id) {
            return existing;
        }
        let font = Arc::new(font);
        let companion = embedded_companion.map(Arc::new);
        // Keep shared lookups consistent across pages: only cache an entry when
        // its paired companion and full descriptor lookup metadata fit together
        // in `max_bytes`. Never store a stripped descriptor spec in `SharedFonts`
        // or return a reduced spec to the caller — a page with room still gets
        // the complete descriptor name.
        let admitted = match &companion {
            Some(comp) => {
                self.budget
                    .try_admit_with_spec(&[&font, comp], descriptor_spec.as_ref(), max_bytes)
            }
            None => self
                .budget
                .try_admit_with_spec(&[&font], descriptor_spec.as_ref(), max_bytes),
        };
        if admitted {
            self.fonts.insert(
                id,
                (
                    Arc::clone(&font),
                    diagnostics,
                    companion.as_ref().map(Arc::clone),
                    descriptor_spec.as_ref().map(Arc::clone),
                ),
            );
        }
        (font, diagnostics, companion, descriptor_spec)
    }
}

impl PdfDocument {
    pub fn open(data: impl Into<Arc<[u8]>>) -> Result<Self> {
        Self::open_with_limits(data, ParseLimits::default())
    }

    pub fn open_with_limits(data: impl Into<Arc<[u8]>>, limits: ParseLimits) -> Result<Self> {
        Self::open_with_password_and_limits(data, b"", limits)
    }

    /// Open an encrypted document with a user or owner password. Returns
    /// [`zpdf_core::Error::WrongPassword`] when the password authenticates as
    /// neither. (A non-encrypted document opens regardless of the password.)
    pub fn open_with_password(data: impl Into<Arc<[u8]>>, password: &[u8]) -> Result<Self> {
        Self::open_with_password_and_limits(data, password, ParseLimits::default())
    }

    pub fn open_with_password_and_limits(
        data: impl Into<Arc<[u8]>>,
        password: &[u8],
        limits: ParseLimits,
    ) -> Result<Self> {
        let file = PdfFile::parse_with_password_and_limits(data, password, limits)?;
        let catalog = Catalog::from_trailer(&file)?;
        Ok(Self {
            file,
            catalog,
            acro_form: OnceLock::new(),
            named_dests: OnceLock::new(),
            shared_fonts: RefCell::new(SharedFonts::default()),
            font_provider: None,
        })
    }

    /// Supply application fonts to page, form and appearance font loading.
    pub fn with_font_provider(mut self, provider: Arc<zpdf_font::FontProvider>) -> Self {
        self.set_font_provider(provider);
        self
    }

    pub fn set_font_provider(&mut self, provider: Arc<zpdf_font::FontProvider>) {
        self.font_provider = Some(provider);
        *self.shared_fonts.get_mut() = SharedFonts::default();
    }

    pub fn font_provider(&self) -> Option<&Arc<zpdf_font::FontProvider>> {
        self.font_provider.as_ref()
    }

    /// True when the document is encrypted (carries an `/Encrypt` dictionary).
    pub fn is_encrypted(&self) -> bool {
        self.file.is_encrypted()
    }

    pub fn page_count(&self) -> usize {
        self.catalog.page_count
    }

    /// Diagnostics collected while traversing or recovering the document's
    /// `/Pages` tree during [`Self::open`]. Callers can check
    /// [`PageTreeDiagnostics::has_issues`] or
    /// [`PageTreeDiagnostics::skipped_page_nodes`] to detect dropped page nodes
    /// or shifted page indices.
    pub fn page_tree_diagnostics(&self) -> PageTreeDiagnostics {
        self.catalog.diagnostics()
    }

    pub fn page(&self, index: usize) -> Result<PdfPage> {
        self.catalog.get_page(&self.file, index)
    }

    /// Page identity without loading its resources or inherited attributes.
    pub fn page_id(&self, index: usize) -> Result<ObjectId> {
        self.catalog.page_id(index)
    }

    pub fn file(&self) -> &PdfFile {
        &self.file
    }

    /// Effective PDF version, including a later catalog `/Version` from an
    /// incremental update. The original header is available via `file().header`.
    pub fn version(&self) -> (u8, u8) {
        self.catalog.version
    }

    /// Get decoded content stream bytes for a page. Returns an error rather
    /// than silently omitting a damaged stream. Use the diagnostic variant to
    /// explicitly consume partial content.
    pub fn page_content_bytes(&self, page: &PdfPage) -> Result<Vec<u8>> {
        let (bytes, diagnostics) = self.page_content_with_diagnostics(page)?;
        diagnostics.ensure_complete()?;
        Ok(bytes)
    }

    /// Decode surviving page content and report any omitted streams. Aggregate
    /// byte/allocation limits remain hard errors. The report is bounded.
    pub fn page_content_with_diagnostics(
        &self,
        page: &PdfPage,
    ) -> Result<(Vec<u8>, zpdf_core::ProcessingDiagnostics)> {
        let mut all_bytes = Vec::new();
        let mut diagnostics = page.content_diagnostics;
        let limit = self.file.limits().max_decoded_stream_bytes;
        for &content_id in &page.contents {
            match self.file.resolve_stream_data(content_id) {
                Ok(bytes) => {
                    let separator = usize::from(!all_bytes.is_empty());
                    let Some(combined_len) = (all_bytes.len() as u64)
                        .checked_add(separator as u64)
                        .and_then(|n| n.checked_add(bytes.len() as u64))
                    else {
                        return Err(Error::StreamSizeLimit(limit));
                    };
                    if combined_len > limit {
                        return Err(Error::StreamSizeLimit(limit));
                    }
                    // Reuse the first decoded stream instead of keeping a
                    // second full copy of a single-stream page's contents.
                    // Keep the existing compact result when a decoder's growth
                    // strategy left excess capacity; retaining that slack until
                    // interpretation ends would trade copies for extra memory.
                    if all_bytes.is_empty() && bytes.capacity() <= bytes.len().max(8) {
                        all_bytes = bytes;
                        continue;
                    }
                    all_bytes
                        .try_reserve(separator.saturating_add(bytes.len()))
                        .map_err(|e| {
                            Error::StreamDecode(format!("page content allocation failed: {e}"))
                        })?;
                    if separator != 0 {
                        all_bytes.push(b'\n');
                    }
                    all_bytes.extend_from_slice(&bytes);
                }
                Err(e) => {
                    diagnostics.record_object_failure(content_id, &e);
                    tracing::warn!("failed to decode content stream {content_id}: {e}");
                }
            }
        }
        Ok((all_bytes, diagnostics))
    }

    /// Load all fonts referenced by a page.
    ///
    /// Fonts already parsed for an earlier page of this document are reused
    /// rather than re-parsed: pages routinely share font objects (a 73-page
    /// corpus document lists 136 font references over as few as 13 distinct
    /// objects), and re-parsing is the dominant part of a page's setup cost.
    pub fn load_page_fonts(&self, page: &PdfPage) -> FontCache {
        font_loader::load_page_fonts(
            self.file(),
            page,
            &mut self.shared_fonts.borrow_mut(),
            self.font_provider.as_ref(),
        )
    }

    /// The font dictionary `font_ref`, parsed at most once per document while
    /// the shared font budget allows. This is the same cache
    /// [`Self::load_page_fonts`] fills, so a font a Form XObject or annotation
    /// appearance references is reused across pages and forms, and a font the
    /// page already loaded is handed back without a second parse. Insert the
    /// result into a page's [`FontCache`] with
    /// [`FontCache::try_insert_shared_with_limit`].
    ///
    /// Uses this document's font provider, which is also the provider
    /// [`Self::load_page_fonts`] attaches to the page caches it builds.
    pub fn shared_font(&self, font_ref: ObjectId) -> Result<Arc<LoadedFont>> {
        Ok(self.shared_font_with_diagnostics(font_ref)?.0)
    }

    /// Like [`Self::shared_font`], also returning any embedded-font fallback
    /// diagnostics associated with `font_ref`.
    pub fn shared_font_with_diagnostics(
        &self,
        font_ref: ObjectId,
    ) -> Result<(Arc<LoadedFont>, zpdf_core::ProcessingDiagnostics)> {
        let (font, diag, _, _) = self.shared_font_with_fallback(font_ref)?;
        Ok((font, diag))
    }

    /// Like [`Self::shared_font_with_diagnostics`], also returning any paired
    /// fallback companion and the embedded `/FontFile*` object id when an
    /// embedded program was kept as primary.
    #[doc(hidden)]
    pub fn shared_font_with_fallback(&self, font_ref: ObjectId) -> Result<SharedFontEntry> {
        font_loader::load_shared_font(
            &self.file,
            font_ref,
            &mut self.shared_fonts.borrow_mut(),
            self.font_provider.as_ref(),
        )
    }

    /// Return a previously cached companion for `font_ref`, if any, without
    /// parsing.
    #[doc(hidden)]
    pub fn cached_shared_font_companion(&self, font_ref: ObjectId) -> Option<Arc<LoadedFont>> {
        self.shared_fonts
            .borrow()
            .get(font_ref)
            .and_then(|(_, _, companion, _)| companion)
    }

    /// Parse a page's annotations into renderable form (/Rect, /F, the
    /// /AS-selected appearance stream, /OC membership). Widget annotations for
    /// interactive-form fields gain a generated appearance when the producer
    /// left none (or set /NeedAppearances).
    pub fn page_annotations(&self, page: &PdfPage) -> Vec<Annotation> {
        annotation::parse_annotations(
            &self.file,
            page,
            &self.catalog,
            self.named_dests(),
            self.acro_form(),
        )
    }

    /// The document's named-destination map, flattened once and cached for the
    /// document's lifetime. Backs link-target resolution so the name tree is
    /// walked at most once, never per page.
    fn named_dests(&self) -> &HashMap<Vec<u8>, PdfObject> {
        self.named_dests
            .get_or_init(|| destinations::collect_named_dests(&self.file))
    }

    /// The document's interactive form (`/AcroForm`), if any. Parsed once and
    /// cached for the lifetime of the document.
    pub fn acro_form(&self) -> Option<&AcroForm> {
        self.acro_form
            .get_or_init(|| AcroForm::parse(&self.file))
            .as_ref()
    }

    /// The document's default optional-content configuration, if any.
    pub fn oc_config(&self) -> Option<OcConfig> {
        optional_content::parse_oc_config(&self.file)
    }

    /// The document-level output intents (catalog `/OutputIntents`). Empty when
    /// the document declares none. Page-level intents (PDF 2.0) are carried on
    /// the page and read via [`PdfDocument::page_output_intents`].
    pub fn output_intents(&self) -> Vec<OutputIntent> {
        output_intents::parse_output_intents(&self.file)
    }

    /// PDF 2.0 page-level `/OutputIntents`, which override the document-level
    /// intents for that page. Empty for pre-2.0 / most documents.
    pub fn page_output_intents<'a>(&self, page: &'a PdfPage) -> &'a [OutputIntent] {
        &page.output_intents
    }

    /// The document's embedded files — file streams registered in the catalog's
    /// `/Names /EmbeddedFiles` name tree (a viewer's "attachments"). Empty when
    /// the document carries none. Pull a file's bytes with
    /// [`PdfDocument::embedded_file_bytes`].
    pub fn embedded_files(&self) -> Vec<EmbeddedFile> {
        embedded_files::parse_embedded_files(&self.file)
    }

    /// Catalog-level associated files (`/Root /AF`, PDF 2.0). Each carries an
    /// `/AFRelationship`. Per PDF 2.0 these are also listed by
    /// [`PdfDocument::embedded_files`]; the two lists usually overlap.
    pub fn associated_files(&self) -> Vec<EmbeddedFile> {
        embedded_files::parse_associated_files(&self.file)
    }

    /// Page-level associated files (`/Page /AF`, PDF 2.0) for one page. `/AF` is
    /// not inheritable, so only the leaf page dictionary is consulted.
    pub fn page_associated_files(&self, page: &PdfPage) -> Vec<EmbeddedFile> {
        match self
            .file
            .resolve(page.id)
            .ok()
            .and_then(|o| o.as_dict().ok().cloned())
        {
            Some(dict) => embedded_files::parse_page_associated_files(&self.file, &dict),
            None => Vec::new(),
        }
    }

    /// Decode and return the bytes of an embedded file. Routes through the
    /// parser's filter pipeline, so it respects `ParseLimits` (max stream size).
    /// Errors if the file specification carries no embedded stream
    /// ([`EmbeddedFile::is_embedded`] is `false`).
    pub fn embedded_file_bytes(&self, file: &EmbeddedFile) -> Result<Vec<u8>> {
        match file.stream {
            Some(id) => self.file.resolve_stream_data(id),
            // An external file specification has nothing to extract; report the
            // absent /EF as a missing key rather than a fake object-corruption
            // error, so a caller can distinguish it from a decode failure.
            None => Err(Error::MissingKey("EF".into())),
        }
    }

    /// The document outline (bookmarks) from the catalog's `/Outlines`, as a
    /// nested tree of [`OutlineItem`]. Each item's `/Dest` or go-to `/A` is
    /// resolved to a [`Destination`]; URI / remote-go-to targets are captured as
    /// strings. Empty when the document has no outline.
    pub fn outline(&self) -> Vec<OutlineItem> {
        outline::parse_outlines(&self.file, &self.catalog)
    }

    /// Like [`Self::outline`], but enforces caller-supplied depth, sibling, and
    /// total-item caps ([`OutlineLimits`]) during breadth-first traversal so a
    /// bloated subtree under an earlier bookmark cannot starve later top-level
    /// bookmarks.
    pub fn outline_with_limits(&self, limits: OutlineLimits) -> Result<Vec<OutlineItem>> {
        Ok(outline::parse_outlines_with_limits(
            &self.file,
            &self.catalog,
            limits,
        ))
    }

    /// Resolve a *named* destination (from a named-destination string/name) to a
    /// [`Destination`]. Tries the `/Names /Dests` name tree and the legacy
    /// `/Root /Dests` dictionary. `None` when the name is unknown.
    pub fn named_destination(&self, name: &[u8]) -> Option<Destination> {
        destinations::resolve_named(&self.file, &self.catalog, name)
    }

    /// Resolve any destination *value* — an explicit `[page /Fit …]` array, a
    /// named-destination name/string, a `<< /D … >>` dictionary, or an indirect
    /// reference to one — to a [`Destination`]. This is what a `/Dest` entry or
    /// a go-to action's `/D` carries; useful for resolving link-annotation
    /// targets. `None` when it does not name a destination.
    pub fn resolve_destination(&self, dest: &PdfObject) -> Option<Destination> {
        destinations::resolve_explicit(&self.file, &self.catalog, dest)
    }

    /// The document information dictionary (`/Info`): title, author, subject,
    /// keywords, creator/producer, and creation/modification dates (raw PDF date
    /// strings). `None` when the document carries no `/Info` or it is empty.
    pub fn info(&self) -> Option<DocInfo> {
        doc_info::parse_info(&self.file)
    }

    /// The document's page labels (`/PageLabels`, ISO 32000-1 §12.4.2): the
    /// number tree mapping page indices to the printed labels a viewer shows and
    /// a user navigates by — e.g. lowercase-roman front matter (`i, ii, …`) then
    /// decimal body (`1, 2, …`), or a prefixed appendix (`A-1, A-2, …`). These
    /// are distinct from the physical 0-based page indices. `None` when the
    /// document declares no page labels. Query a page with [`PageLabels::label`].
    pub fn page_labels(&self) -> Option<PageLabels> {
        page_labels::parse_page_labels(&self.file)
    }

    /// The document's XMP metadata (`/Metadata`, ISO 32000-1 §14.3.2): the common
    /// Dublin Core / XMP / PDF-schema properties (title, authors, description,
    /// keywords, producer, creator tool, dates), read with a bounded scrape (no
    /// XML engine; entity-expansion-safe). `None` when the document carries no
    /// `/Metadata` or none of the recognized properties. PDF 2.0 prefers this
    /// over the `/Info` dictionary ([`PdfDocument::info`]).
    pub fn xmp_metadata(&self) -> Option<XmpMetadata> {
        xmp::parse_xmp(&self.file)
    }

    /// The raw bytes of the catalog's `/Metadata` XMP packet (decoded through the
    /// filter pipeline, respecting `ParseLimits`), for callers that want to parse
    /// the RDF/XML themselves. `None` when the document carries no `/Metadata`.
    pub fn metadata_bytes(&self) -> Option<Vec<u8>> {
        xmp::metadata_bytes(&self.file)
    }

    /// The document's logical structure tree (`/StructTreeRoot`, ISO 32000-1
    /// §14.7–14.8): the Tagged-PDF tree of structure elements (headings,
    /// paragraphs, lists, tables, figures …) with their roles, accessibility
    /// text, and marked-content / object associations. `None` when the document
    /// declares no structure tree. Read-only; runs only when called.
    pub fn struct_tree(&self) -> Option<StructTree> {
        structure::parse_struct_tree(&self.file, &self.catalog)
    }

    /// Like [`Self::struct_tree`], also returning stream-scoped `/ActualText`
    /// MCID coverage and per-kid stream ownership for structured text assembly
    /// and completeness checks.
    #[doc(hidden)]
    pub fn struct_tree_with_streams(&self) -> Option<(StructTree, structure::StructTreeStreams)> {
        structure::parse_struct_tree_with_streams(&self.file, &self.catalog)
    }

    /// Whether the document declares Tagged-PDF conformance via the catalog's
    /// `/MarkInfo` dictionary (`/Marked true`). Independent of whether a
    /// [`PdfDocument::struct_tree`] is actually present.
    pub fn is_tagged(&self) -> bool {
        structure::is_tagged(&self.file)
    }

    /// The document's digital signatures (`/Sig` form fields, ISO 32000-1
    /// §12.8). Each [`Signature`] carries the signature dictionary's metadata,
    /// its `/ByteRange` coverage, a byte-range **integrity** verdict
    /// ([`DigestStatus`]) obtained by recomputing the covered-bytes digest and
    /// comparing it to the digest embedded in the CMS blob, and a
    /// **cryptographic** verdict ([`CryptoStatus`]) from verifying the signer's
    /// RSA/ECDSA signature over the signed attributes against the embedded
    /// certificate's public key. This does *not* validate certificate trust,
    /// revocation, or signing-time validity — see the [`signature`] module docs
    /// and [`Signature::is_cryptographically_valid`]. Empty when the document
    /// carries no signatures. Read-only; runs only when called.
    pub fn signatures(&self) -> Vec<Signature> {
        signature::parse_signatures(&self.file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_version_honors_catalog_upgrades() {
        for (entry, expected) in [
            ("/Version /1.7", (1, 7)),
            ("/Version 4 0 R", (2, 0)),
            ("/Version /1.3", (1, 4)),
            ("/Version /1.7extra", (1, 4)),
            ("/Version 1.7", (1, 4)),
            ("/Version 99 0 R", (1, 4)),
            ("", (1, 4)),
        ] {
            let doc = PdfDocument::open(test_util::build_pdf_with_version(
                1,
                4,
                &[
                    &format!("<< /Type /Catalog /Pages 2 0 R {entry} >>"),
                    "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
                    "/2.0",
                ],
            ))
            .expect("open");
            assert_eq!(doc.version(), expected, "{entry}");
            assert_eq!((doc.file().header.major, doc.file().header.minor), (1, 4));
        }
    }

    #[test]
    fn document_cache_charges_mappings_while_sharing_programs() {
        let data: Arc<[u8]> = Arc::from(&b"program"[..]);
        let make_font = || {
            let mut font = LoadedFont::new_placeholder("Mapping".into());
            font.font_data = Some(Arc::clone(&data));
            font.to_unicode = Some(zpdf_font::cmap::ToUnicodeMap::parse(
                b"1 beginbfchar <41> <0041> endbfchar",
            ));
            font
        };
        let first_cost = make_font().estimated_cache_bytes();
        let total = first_cost * 2 - data.len() as u64;
        let mut shared = SharedFonts::default();
        let clean = zpdf_core::ProcessingDiagnostics::default();
        shared.admit(
            ObjectId(1, 0),
            make_font(),
            clean,
            None,
            None,
            first_cost - 1,
        );
        assert!(shared.get(ObjectId(1, 0)).is_none());
        let (first, _, _, _) =
            shared.admit(ObjectId(1, 0), make_font(), clean, None, None, first_cost);
        assert!(Arc::ptr_eq(&first, &shared.get(ObjectId(1, 0)).unwrap().0));
        shared.admit(ObjectId(2, 0), make_font(), clean, None, None, total - 1);
        assert!(shared.get(ObjectId(2, 0)).is_none());
        shared.admit(ObjectId(2, 0), make_font(), clean, None, None, total);
        assert_eq!(shared.budget.bytes_used(), total);
        shared.refresh_provider(Some(1));
        assert_eq!(shared.fonts.len(), 2);
        assert_eq!(shared.budget.bytes_used(), total);
    }

    #[test]
    fn shared_fonts_caches_primary_and_companion_atomically() {
        let make_font = |name: &str, bytes: &[u8]| {
            let mut font = LoadedFont::new_placeholder(name.into());
            font.font_data = Some(Arc::from(bytes));
            font
        };
        let filler = make_font("Filler", &[1u8; 16]);
        let primary = make_font("Primary", &[2u8; 16]);
        let companion = make_font("Companion", &[3u8; 16]);
        let filler_cost = filler.estimated_cache_bytes();
        let primary_cost = primary.estimated_cache_bytes();
        let companion_cost = companion.estimated_cache_bytes();

        let mut shared = SharedFonts::default();
        let clean = zpdf_core::ProcessingDiagnostics::default();
        let mut fallback = zpdf_core::ProcessingDiagnostics::default();
        fallback.record_embedded_font_fallback(Some(ObjectId(2, 0)));

        // Partially fill the shared cache so primary alone fits, but primary + companion does not.
        let budget = filler_cost + primary_cost + companion_cost - 1;
        shared.admit(ObjectId(1, 0), filler, clean, None, None, budget);
        assert_eq!(shared.budget.bytes_used(), filler_cost);

        let (_, _, returned_comp, _) = shared.admit(
            ObjectId(2, 0),
            make_font("Primary", &[2u8; 16]),
            fallback,
            Some(make_font("Companion", &[3u8; 16])),
            None,
            budget,
        );
        assert!(returned_comp.is_some());
        assert!(
            shared.get(ObjectId(2, 0)).is_none(),
            "must not cache a primary-only truncated entry when companion does not fit"
        );
        assert_eq!(shared.budget.bytes_used(), filler_cost);

        // When both fit together, the pair is cached atomically.
        let full_budget = filler_cost + primary_cost + companion_cost;
        let (p, _, c, _) = shared.admit(
            ObjectId(2, 0),
            primary,
            fallback,
            Some(companion),
            None,
            full_budget,
        );
        let cached = shared.get(ObjectId(2, 0)).expect("pair cached");
        assert!(Arc::ptr_eq(&p, &cached.0));
        assert!(Arc::ptr_eq(c.as_ref().unwrap(), cached.2.as_ref().unwrap()));
        assert_eq!(shared.budget.bytes_used(), full_budget);
    }

    #[test]
    fn combined_page_content_respects_decode_limit() {
        let pdf = test_util::build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Contents [4 0 R 5 0 R] >>",
            "<< /Length 3 >>\nstream\nABC\nendstream",
            "<< /Length 3 >>\nstream\nDEF\nendstream",
        ]);
        let limits = ParseLimits {
            max_decoded_stream_bytes: 6,
            ..ParseLimits::default()
        };
        let doc = PdfDocument::open_with_limits(pdf, limits).unwrap();
        let page = doc.page(0).unwrap();
        assert!(matches!(
            doc.page_content_bytes(&page),
            Err(Error::StreamSizeLimit(6))
        ));
    }

    /// Pages of one document share the fonts they have in common: the second
    /// page's load reuses the font parsed for the first instead of re-parsing
    /// it. Parsing dominates a page's setup cost, and pages routinely reference
    /// the same font objects (the corpus's 73-page document lists 136 font
    /// references over 13 distinct objects).
    #[test]
    fn a_documents_pages_share_one_parsed_font() {
        // Two pages, each with its own /Resources naming the *same* font object.
        let pdf = test_util::build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Contents 6 0 R \
             /Resources << /Font << /F1 5 0 R >> >> >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Contents 6 0 R \
             /Resources << /Font << /F1 5 0 R >> >> >>",
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
            "<< /Length 0 >>\nstream\n\nendstream",
        ]);
        let doc = PdfDocument::open(pdf).unwrap();
        let first = doc.load_page_fonts(&doc.page(0).unwrap());
        let second = doc.load_page_fonts(&doc.page(1).unwrap());

        let (first_id, first_font) = first.get_by_name("F1").expect("page 0 font");
        let (second_id, second_font) = second.get_by_name("F1").expect("page 1 font");
        assert_eq!(first_id, second_id, "each page numbers its own cache");
        assert!(
            std::ptr::eq(first_font, second_font),
            "the second page must reuse the parsed font, not parse it again"
        );
        assert_eq!(
            doc.shared_fonts.borrow().fonts.len(),
            1,
            "one distinct font object, one parse"
        );
    }

    /// Fonts referenced outside the page resources (Form XObjects, annotation
    /// appearances) go through the same document cache as page fonts.
    #[test]
    fn form_fonts_share_the_document_font_cache() {
        let pdf = test_util::build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Contents 7 0 R \
             /Resources << /Font << /F1 5 0 R >> >> >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Contents 7 0 R \
             /Resources << /Font << /F2 6 0 R >> >> >>",
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
            "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>",
            "<< /Length 0 >>\nstream\n\nendstream",
        ]);
        let doc = PdfDocument::open(pdf).unwrap();

        // A page font is handed back to a form without a second parse.
        let page_fonts = doc.load_page_fonts(&doc.page(0).unwrap());
        let (_, page_font) = page_fonts.get_by_name("F1").expect("page font");
        let from_form = doc.shared_font(ObjectId(5, 0)).expect("shared font");
        assert!(std::ptr::eq(page_font, &*from_form));

        // A font first met in a form is parsed once and reused by later forms
        // and by a later page that lists it.
        let first = doc.shared_font(ObjectId(6, 0)).expect("form font");
        let again = doc.shared_font(ObjectId(6, 0)).expect("form font");
        assert!(Arc::ptr_eq(&first, &again));
        let page_fonts = doc.load_page_fonts(&doc.page(1).unwrap());
        let (_, page_font) = page_fonts.get_by_name("F2").expect("page font");
        assert!(std::ptr::eq(page_font, &*first));
        assert_eq!(doc.shared_fonts.borrow().fonts.len(), 2);

        // A reference that is not a font dictionary is an error, not a font.
        assert!(doc.shared_font(ObjectId(7, 0)).is_err());
    }
}

#[cfg(test)]
pub(crate) mod test_util {
    /// Build a synthetic PDF from numbered object bodies (index `i` becomes
    /// object `i + 1`), with a correct xref table and a trailer whose /Root is
    /// object 1. Offsets are computed, so bodies can be edited freely. The
    /// header is `%PDF-1.7`; use [`build_pdf_with_version`] for a different
    /// version (e.g. a PDF 2.0 header for PDF/UA-2 tests).
    pub fn build_pdf(objects: &[&str]) -> Vec<u8> {
        build_pdf_with_header("%PDF-1.7\n", objects)
    }

    /// Like [`build_pdf`] but with a caller-specified header version line, e.g.
    /// `build_pdf_with_version(2, 0, objects)` writes `%PDF-2.0`. Used by tests
    /// that need a non-1.7 header (PDF/UA-2 requires a 2.0 header).
    pub fn build_pdf_with_version(major: u8, minor: u8, objects: &[&str]) -> Vec<u8> {
        build_pdf_with_header(&format!("%PDF-{major}.{minor}\n"), objects)
    }

    fn build_pdf_with_header(header: &str, objects: &[&str]) -> Vec<u8> {
        let mut buf = Vec::from(header.as_bytes());
        let mut offsets = Vec::with_capacity(objects.len());
        for (i, body) in objects.iter().enumerate() {
            offsets.push(buf.len());
            buf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let xref_off = buf.len();
        buf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for off in &offsets {
            buf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        buf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        buf
    }
}
