mod conversion;
mod page_pipeline;
pub use page_pipeline::{
    interpret_page, interpret_page_with_cache, InterpretedPage, PageInterpretOptions,
};

pub use conversion::{
    convert_pdf, ConversionMode, ConversionOptions, ConvertedDocument, ConvertedImage,
    ConvertedPage, ImagePlacement,
};
pub use zpdf_color::{IccCache, IccTransform};
pub use zpdf_content::interpreter::ContentInterpreter;
pub use zpdf_content::output_intent_cmyk_profile;
pub use zpdf_content::search::{search_spans, SearchHit};
pub use zpdf_content::stats::InterpretStats;
pub use zpdf_content::tables::{detect_tables, detect_tables_with_rules, RuleLine, Table};
pub use zpdf_content::text::{spans_to_text, struct_ordered_text, TextGlyph, TextSpan};
#[doc(hidden)]
pub use zpdf_content::text::{struct_ordered_text_with_streams, SpanStreamBinding};
pub use zpdf_core::*;
pub use zpdf_display_list as display_list;
pub use zpdf_display_list::DisplayList;
pub use zpdf_document::ink::{InkAnnotDict, InkAnnotationBuilder};
pub use zpdf_document::pdfa;
pub use zpdf_document::pdfua;
pub use zpdf_document::pdfx;
#[doc(hidden)]
pub use zpdf_document::structure::StructTreeStreams;
pub use zpdf_document::trust;
pub use zpdf_document::{
    AcroForm, Annotation, ByteRangeCoverage, CryptoStatus, DestView, Destination, DigestStatus,
    DocInfo, EmbeddedFile, EmbeddedSource, FieldKind, FieldValue, FormField,
    GeographicCoordinateSystem, Measure, OcConfig, OutlineItem, OutlineLimits, OutputIntent,
    PageLabelStyle, PageLabels, PageTreeDiagnostics, PdfDocument, PdfPage, ResourceDict,
    RevocationStatus, Signature, StructElem, StructKid, StructRole, StructTree, XmpMetadata,
};
pub use zpdf_font::{
    DrawingGlyph, FontCache, FontCharacter, FontPack, FontPackFormat, FontPackLimits, FontProvider,
    FontProviderLimits, PlatformFontResolver, RegisteredFontId, RegisteredFontPackId,
    RegisteredGlyph, SubstituteHints, SystemFontMatch,
};
pub use zpdf_image::{DecodedImage, ImageCache};
pub use zpdf_parser::{DecodedStreamData, PdfFile};
pub use zpdf_render::{RenderBackend, StageStats};
pub use zpdf_writer::{
    copy_object_graph, extract_pages, rewrite_pdf, AnnotationSpec, FormFiller, IncrementalWriter,
    InfoUpdate, MarkupKind, ObjectIdMap, RewriteOptions, SignatureOptions, SigningKey, StampImage,
    StampItem,
};

#[cfg(feature = "cpu-render")]
pub mod cpu {
    pub use zpdf_render_cpu::*;
}

#[cfg(feature = "gpu-render")]
pub mod gpu {
    pub use zpdf_render_wgpu::*;
}
