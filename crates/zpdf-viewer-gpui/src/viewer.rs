use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    canvas, div, img, point, prelude::*, px, rgb, App, Context, FocusHandle, Focusable, FontWeight,
    InteractiveElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement,
    Path, PathBuilder, Pixels, Point, Rgba, StatefulInteractiveElement, Styled, StyledImage,
    Window,
};
use zpdf::gpu::GpuContext;
use zpdf::{ObjectId, PdfObject, Rect};
use zpdf_document::{InkAnnotDict, InkAnnotationBuilder};
use zpdf_writer::IncrementalWriter;

use crate::actions::{
    ActualSize, AddConfidentialStamp, AddDraftStamp, AddWatermark, CancelAnnotation,
    DeleteSelected, FirstPage, FitWidth, LastPage, NextPage, PreviousPage, SaveAnnotation,
    SaveEdits, ToggleInkMode, ToggleSelectMode, ZoomIn, ZoomOut,
};
use crate::document::{
    load_document, DocumentError, LoadedDocument, PagePreview, PageSummary, SaveError,
};

const PREVIEW_DPI: f32 = 144.0;
const MIN_ZOOM: f32 = 0.35;
const MAX_ZOOM: f32 = 3.5;
const ZOOM_STEP: f32 = 1.2;
const SIDEBAR_WIDTH: f32 = 264.0;
const PAGE_VIEWPORT_CHROME: f32 = 220.0;
const MAX_INK_POINTS_PER_STROKE: usize = 100_000;
const MAX_INK_POINTS_PER_PAGE: usize = 200_000;
const INK_STROKE_CHUNK_POINTS: usize = 512;
const MAX_PREVIEW_CACHE_BYTES: u64 = 384 * 1024 * 1024;
type ButtonPalette = (u32, u32, u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InkCanvasTransform {
    zoom_bits: u32,
    origin_x_bits: u32,
    origin_y_bits: u32,
    stroke_width_bits: u32,
}

impl InkCanvasTransform {
    fn canonical_bits(value: f32) -> u32 {
        if value == 0.0 {
            0.0f32.to_bits()
        } else {
            value.to_bits()
        }
    }

    fn new(zoom: f32, origin: Point<Pixels>, stroke_width: f32) -> Self {
        Self {
            zoom_bits: Self::canonical_bits(zoom),
            origin_x_bits: Self::canonical_bits(f32::from(origin.x)),
            origin_y_bits: Self::canonical_bits(f32::from(origin.y)),
            stroke_width_bits: Self::canonical_bits(stroke_width),
        }
    }

    fn zoom(self) -> f32 {
        f32::from_bits(self.zoom_bits)
    }

    fn origin_x(self) -> f32 {
        f32::from_bits(self.origin_x_bits)
    }

    fn origin_y(self) -> f32 {
        f32::from_bits(self.origin_y_bits)
    }

    fn stroke_width(self) -> f32 {
        f32::from_bits(self.stroke_width_bits)
    }

    fn to_window_point(self, unzoomed: (f32, f32)) -> Point<Pixels> {
        let zoom = self.zoom();
        point(
            px(self.origin_x() + unzoomed.0 * zoom),
            px(self.origin_y() + unzoomed.1 * zoom),
        )
    }
}

fn build_round_cap_path(center: Point<Pixels>, radius: f32) -> Option<Path<Pixels>> {
    if !radius.is_finite() || radius <= 0.0 {
        return None;
    }
    let r = px(radius);
    let radii = point(r, r);
    let mut builder = PathBuilder::fill();
    builder.move_to(point(center.x - r, center.y));
    builder.arc_to(radii, px(0.0), false, true, point(center.x + r, center.y));
    builder.arc_to(radii, px(0.0), false, true, point(center.x - r, center.y));
    builder.close();
    builder.build().ok()
}

fn build_stroke_chunk_path(
    points: &[(f32, f32)],
    transform: InkCanvasTransform,
) -> Option<Path<Pixels>> {
    match points {
        [] => None,
        [only] => {
            let center = transform.to_window_point(*only);
            let radius = (transform.stroke_width() * 0.5).max(2.0);
            build_round_cap_path(center, radius)
        }
        [first, rest @ ..] => {
            let mut builder = PathBuilder::stroke(px(transform.stroke_width()));
            builder.move_to(transform.to_window_point(*first));
            for &pt in rest {
                builder.line_to(transform.to_window_point(pt));
            }
            builder.build().ok()
        }
    }
}

fn build_chunk_with_junction_cap(
    points: &[(f32, f32)],
    transform: InkCanvasTransform,
    include_start_junction_cap: bool,
) -> Vec<Path<Pixels>> {
    let mut paths = Vec::with_capacity(if include_start_junction_cap { 2 } else { 1 });
    if include_start_junction_cap {
        if let Some(&junction) = points.first() {
            // GPUI's `PathBuilder::stroke` uses butt caps without exposing
            // line-cap options, so bridge each 512-point chunk junction with a
            // filled round cap of radius `stroke_width / 2` to avoid a notch.
            if let Some(cap) = build_round_cap_path(
                transform.to_window_point(junction),
                transform.stroke_width() * 0.5,
            ) {
                paths.push(cap);
            }
        }
    }
    if let Some(path) = build_stroke_chunk_path(points, transform) {
        paths.push(path);
    }
    paths
}

fn build_stroke_paths(points: &[(f32, f32)], transform: InkCanvasTransform) -> Vec<Path<Pixels>> {
    if points.is_empty() {
        return Vec::new();
    }
    if points.len() == 1 {
        return build_stroke_chunk_path(points, transform)
            .into_iter()
            .collect();
    }

    let step = INK_STROKE_CHUNK_POINTS - 1;
    let mut paths = Vec::new();
    let mut start = 0;
    while start + 1 < points.len() {
        let end = (start + INK_STROKE_CHUNK_POINTS).min(points.len());
        paths.extend(build_chunk_with_junction_cap(
            &points[start..end],
            transform,
            start > 0,
        ));
        if end == points.len() {
            break;
        }
        start += step;
    }
    paths
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InkPointResult {
    Added,
    Ignored,
    StrokeLimitReached,
    PageLimitReached,
}

struct InkPaintBatch {
    finished: Vec<Arc<[Path<Pixels>]>>,
    active_chunks: Vec<Arc<[Path<Pixels>]>>,
    active_tail: Option<Arc<[Path<Pixels>]>>,
}

struct InkOverlayState {
    finished_strokes: Vec<Vec<(f32, f32)>>,
    current_stroke: Vec<(f32, f32)>,
    completed_points: usize,
    is_drawing: bool,
    page_limit_reported: bool,
    page_origin: Point<Pixels>,
    max_points_per_stroke: usize,
    max_points_per_page: usize,
    revision: u64,
    active_revision: u64,
    cached_revision: u64,
    cached_transform: Option<InkCanvasTransform>,
    cached_finished_paths: Vec<Arc<[Path<Pixels>]>>,
    cached_active_revision: u64,
    cached_active_chunks: Vec<Arc<[Path<Pixels>]>>,
    cached_active_len: usize,
    cached_active_tail: Option<Arc<[Path<Pixels>]>>,
    finished_stroke_builds: usize,
}

impl InkOverlayState {
    fn new() -> Self {
        Self::with_limits(MAX_INK_POINTS_PER_STROKE, MAX_INK_POINTS_PER_PAGE)
    }

    fn with_limits(max_points_per_stroke: usize, max_points_per_page: usize) -> Self {
        Self {
            finished_strokes: Vec::new(),
            current_stroke: Vec::new(),
            completed_points: 0,
            is_drawing: false,
            page_limit_reported: false,
            page_origin: point(px(0.0), px(0.0)),
            max_points_per_stroke,
            max_points_per_page,
            revision: 0,
            active_revision: 0,
            cached_revision: 0,
            cached_transform: None,
            cached_finished_paths: Vec::new(),
            cached_active_revision: 0,
            cached_active_chunks: Vec::new(),
            cached_active_len: 0,
            cached_active_tail: None,
            finished_stroke_builds: 0,
        }
    }

    fn total_points(&self) -> usize {
        self.completed_points + self.current_stroke.len()
    }

    fn finished_stroke_count(&self) -> usize {
        self.finished_strokes.len()
    }

    fn page_origin(&self) -> Point<Pixels> {
        self.page_origin
    }

    fn set_page_origin(&mut self, origin: Point<Pixels>) {
        self.page_origin = origin;
    }

    fn begin_stroke(&mut self, unzoomed_point: (f32, f32)) -> bool {
        self.current_stroke.clear();
        self.active_revision = self.active_revision.wrapping_add(1);
        if self.completed_points >= self.max_points_per_page || self.max_points_per_stroke == 0 {
            self.is_drawing = false;
            return false;
        }
        self.is_drawing = true;
        self.page_limit_reported = false;
        self.current_stroke.push(unzoomed_point);
        true
    }

    fn push_point(&mut self, unzoomed_point: (f32, f32), zoom: f32) -> InkPointResult {
        if !self.is_drawing {
            return InkPointResult::Ignored;
        }
        if self.current_stroke.len() >= self.max_points_per_stroke {
            return InkPointResult::StrokeLimitReached;
        }
        if self.total_points() >= self.max_points_per_page {
            if self.page_limit_reported {
                return InkPointResult::Ignored;
            }
            self.page_limit_reported = true;
            return InkPointResult::PageLimitReached;
        }
        if self.current_stroke.last().is_some_and(|last| {
            let dx = (last.0 - unzoomed_point.0) * zoom;
            let dy = (last.1 - unzoomed_point.1) * zoom;
            dx * dx + dy * dy < 0.25
        }) {
            return InkPointResult::Ignored;
        }
        self.current_stroke.push(unzoomed_point);
        InkPointResult::Added
    }

    fn finish_stroke(&mut self) -> bool {
        if !self.is_drawing {
            return false;
        }
        self.is_drawing = false;
        self.active_revision = self.active_revision.wrapping_add(1);
        if !self.current_stroke.is_empty() {
            let stroke = std::mem::take(&mut self.current_stroke);
            self.completed_points += stroke.len();
            self.finished_strokes.push(stroke);
            return true;
        }
        false
    }

    fn clear(&mut self) {
        self.finished_strokes.clear();
        self.current_stroke.clear();
        self.completed_points = 0;
        self.is_drawing = false;
        self.page_limit_reported = false;
        self.revision = self.revision.wrapping_add(1);
        self.active_revision = self.active_revision.wrapping_add(1);
        self.cached_transform = None;
        self.cached_finished_paths.clear();
        self.cached_active_chunks.clear();
        self.cached_active_len = 0;
        self.cached_active_tail = None;
    }

    fn prepare_paint_paths(&mut self, transform: InkCanvasTransform) -> InkPaintBatch {
        if self.cached_revision != self.revision || self.cached_transform != Some(transform) {
            self.cached_finished_paths.clear();
            self.cached_active_chunks.clear();
            self.cached_active_tail = None;
            self.cached_active_len = 0;
            self.cached_revision = self.revision;
            self.cached_transform = Some(transform);
            self.cached_active_revision = self.active_revision;
        }

        if self.cached_finished_paths.len() > self.finished_strokes.len() {
            self.cached_finished_paths.clear();
        }
        while self.cached_finished_paths.len() < self.finished_strokes.len() {
            let idx = self.cached_finished_paths.len();
            let paths = build_stroke_paths(&self.finished_strokes[idx], transform);
            self.cached_finished_paths.push(Arc::from(paths));
            self.finished_stroke_builds += 1;
        }

        if self.cached_active_revision != self.active_revision
            || self.current_stroke.len() < self.cached_active_len
        {
            self.cached_active_chunks.clear();
            self.cached_active_tail = None;
            self.cached_active_len = 0;
            self.cached_active_revision = self.active_revision;
        }

        if self.current_stroke.is_empty() {
            self.cached_active_chunks.clear();
            self.cached_active_tail = None;
            self.cached_active_len = 0;
        } else {
            let step = INK_STROKE_CHUNK_POINTS - 1;
            let num_full_chunks = if self.current_stroke.len() >= INK_STROKE_CHUNK_POINTS {
                (self.current_stroke.len() - 1) / step
            } else {
                0
            };

            while self.cached_active_chunks.len() < num_full_chunks {
                let chunk_idx = self.cached_active_chunks.len();
                let start = chunk_idx * step;
                let end = start + INK_STROKE_CHUNK_POINTS;
                let paths = build_chunk_with_junction_cap(
                    &self.current_stroke[start..end],
                    transform,
                    chunk_idx > 0,
                );
                self.cached_active_chunks.push(Arc::from(paths));
            }

            if self.cached_active_len != self.current_stroke.len() {
                let tail_start = num_full_chunks * step;
                let tail = &self.current_stroke[tail_start..];
                self.cached_active_tail = if tail.len() >= 2
                    || (num_full_chunks == 0 && tail.len() == 1)
                {
                    let paths = build_chunk_with_junction_cap(tail, transform, num_full_chunks > 0);
                    (!paths.is_empty()).then(|| Arc::from(paths))
                } else {
                    None
                };
                self.cached_active_len = self.current_stroke.len();
            }
        }

        InkPaintBatch {
            finished: self.cached_finished_paths.clone(),
            active_chunks: self.cached_active_chunks.clone(),
            active_tail: self.cached_active_tail.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum AnnotationMode {
    None,
    Ink,
    Select,
}

#[derive(Debug, Clone)]
struct EditableAnnotation {
    object_id: ObjectId,
    #[allow(dead_code)]
    page_index: usize,
    #[allow(dead_code)]
    subtype: String,
    #[allow(dead_code)]
    original_rect: Rect,
    current_rect: Rect,
}

#[derive(Debug, Clone)]
enum EditOperation {
    Move {
        object_id: ObjectId,
        #[allow(dead_code)]
        page_index: usize,
        new_rect: Rect,
    },
    Delete {
        object_id: ObjectId,
        page_index: usize,
    },
}

#[derive(Debug, Default)]
struct EditBuffer {
    operations: HashMap<ObjectId, EditOperation>,
}

impl EditBuffer {
    fn add(&mut self, op: EditOperation) {
        let id = match &op {
            EditOperation::Move { object_id, .. } => *object_id,
            EditOperation::Delete { object_id, .. } => *object_id,
        };
        self.operations.insert(id, op);
    }

    fn clear(&mut self) {
        self.operations.clear();
    }

    fn is_empty(&self) -> bool {
        self.operations.is_empty()
    }
}

#[derive(Debug, Clone)]
enum DragState {
    MovingAnnotation {
        annotation_id: ObjectId,
        start_screen_pos: (f32, f32),
        start_pdf_rect: Rect,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(dead_code)]
enum ResizeHandle {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    Top,
    Bottom,
    Left,
    Right,
}

enum HitTestResult {
    None,
    AnnotationBody { annotation_id: ObjectId },
}

pub struct Viewer {
    document: LoadedDocument,
    focus_handle: FocusHandle,
    current_page: usize,
    zoom: f32,
    fit_width: bool,
    page_cache: HashMap<usize, PagePreview>,
    gpu_context: Option<GpuContext>,
    last_error: Option<String>,

    // Ink annotation state
    annotation_mode: AnnotationMode,
    ink: Rc<RefCell<InkOverlayState>>,
    ink_color: (f64, f64, f64),
    ink_width: f64,

    // Selection mode state
    page_annotations: Vec<EditableAnnotation>,
    selected_annotation: Option<ObjectId>,
    edit_buffer: EditBuffer,
    drag_state: Option<DragState>,

    // Current rendered image bounds (for coordinate conversion)
    current_image_width: f32,
    current_image_height: f32,
}

fn apply_edit_buffer(writer: &mut IncrementalWriter, edit_buffer: &EditBuffer) -> zpdf::Result<()> {
    for op in edit_buffer.operations.values() {
        match op {
            EditOperation::Move {
                object_id,
                new_rect,
                ..
            } => writer.update_annotation_rect(*object_id, *new_rect)?,
            EditOperation::Delete {
                object_id,
                page_index,
            } => writer.delete_annotation(*page_index, *object_id)?,
        }
    }
    Ok(())
}

fn commit_buffered_edits(
    document: &LoadedDocument,
    edit_buffer: &mut EditBuffer,
) -> Result<usize, SaveError> {
    document.save_incremental_update(|writer| apply_edit_buffer(writer, edit_buffer))?;
    let num_edits = edit_buffer.operations.len();
    edit_buffer.clear();
    Ok(num_edits)
}

// Stamping writes immediately and reloads a different document snapshot.
// Require the user to resolve pending work before that reload clears it.
fn stamp_blocker(edits: &EditBuffer, ink: &InkOverlayState) -> Option<&'static str> {
    if ink.total_points() != 0 {
        Some("Save or cancel ink before stamping")
    } else if !edits.is_empty() {
        Some("Save annotation edits with Ctrl/Cmd+S before stamping")
    } else {
        None
    }
}

fn commit_stamp(
    document: &LoadedDocument,
    page_index: usize,
    stamp: zpdf::StampItem,
    edits: &EditBuffer,
    ink: &InkOverlayState,
) -> Result<(), String> {
    if let Some(message) = stamp_blocker(edits, ink) {
        return Err(message.into());
    }
    document
        .save_incremental_update(|writer| writer.stamp_page(page_index, &[stamp]))
        .map_err(|e| format!("Failed to stamp: {e}"))
}

#[allow(clippy::too_many_arguments)]
fn reload_document_state(
    document: &mut LoadedDocument,
    current_page: &mut usize,
    page_cache: &mut HashMap<usize, PagePreview>,
    selected_annotation: &mut Option<ObjectId>,
    drag_state: &mut Option<DragState>,
    page_annotations: &mut Vec<EditableAnnotation>,
    edit_buffer: &mut EditBuffer,
    ink: &Rc<RefCell<InkOverlayState>>,
) -> Result<bool, DocumentError> {
    let path = document.summary.path.clone();
    let reloaded = load_document(path)?;
    let content_changed = reloaded.content_sha256() != document.content_sha256();
    *document = reloaded;
    *current_page = (*current_page).min(document.summary.page_count.saturating_sub(1));
    page_cache.clear();
    *selected_annotation = None;
    *drag_state = None;
    page_annotations.clear();
    if content_changed {
        edit_buffer.clear();
        ink.borrow_mut().clear();
    }
    Ok(content_changed)
}

impl Viewer {
    pub fn new(document: LoadedDocument, cx: &mut Context<Self>) -> Self {
        Self {
            document,
            focus_handle: cx.focus_handle(),
            current_page: 0,
            zoom: 1.0,
            fit_width: true,
            page_cache: HashMap::new(),
            gpu_context: None,
            last_error: None,
            annotation_mode: AnnotationMode::None,
            ink: Rc::new(RefCell::new(InkOverlayState::new())),
            ink_color: (0.0, 0.0, 0.0), // black
            ink_width: 2.0,
            page_annotations: Vec::new(),
            selected_annotation: None,
            edit_buffer: EditBuffer::default(),
            drag_state: None,
            current_image_width: 0.0,
            current_image_height: 0.0,
        }
    }

    pub fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }

    fn document_name(&self) -> String {
        self.document
            .summary
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Untitled PDF")
            .to_string()
    }

    fn document_path_label(&self) -> String {
        self.document.summary.path.display().to_string()
    }

    fn version_label(&self) -> String {
        format!(
            "PDF-{}.{}",
            self.document.summary.version.0, self.document.summary.version.1
        )
    }

    fn reload_document(&mut self) -> Result<bool, DocumentError> {
        reload_document_state(
            &mut self.document,
            &mut self.current_page,
            &mut self.page_cache,
            &mut self.selected_annotation,
            &mut self.drag_state,
            &mut self.page_annotations,
            &mut self.edit_buffer,
            &self.ink,
        )
    }

    fn set_page(&mut self, page: usize, cx: &mut Context<Self>) {
        let clamped = page.min(self.document.summary.page_count.saturating_sub(1));
        if clamped != self.current_page {
            self.current_page = clamped;
            self.last_error = None;
            self.ink.borrow_mut().clear();
            self.selected_annotation = None;
            self.drag_state = None;
            if self.annotation_mode == AnnotationMode::Select {
                self.load_page_annotations(cx);
            } else {
                self.page_annotations.clear();
            }
            cx.notify();
        }
    }

    fn zoom_to(&mut self, zoom: f32, cx: &mut Context<Self>) {
        self.zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        self.fit_width = false;
        cx.notify();
    }

    fn next_page(&mut self, _: &NextPage, _: &mut Window, cx: &mut Context<Self>) {
        self.set_page(self.current_page + 1, cx);
    }

    fn previous_page(&mut self, _: &PreviousPage, _: &mut Window, cx: &mut Context<Self>) {
        self.set_page(self.current_page.saturating_sub(1), cx);
    }

    fn first_page(&mut self, _: &FirstPage, _: &mut Window, cx: &mut Context<Self>) {
        self.set_page(0, cx);
    }

    fn last_page(&mut self, _: &LastPage, _: &mut Window, cx: &mut Context<Self>) {
        self.set_page(self.document.summary.page_count.saturating_sub(1), cx);
    }

    fn zoom_in(&mut self, _: &ZoomIn, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_to(self.effective_zoom(window) * ZOOM_STEP, cx);
    }

    fn zoom_out(&mut self, _: &ZoomOut, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_to(self.effective_zoom(window) / ZOOM_STEP, cx);
    }

    fn actual_size(&mut self, _: &ActualSize, _: &mut Window, cx: &mut Context<Self>) {
        self.zoom = 1.0;
        self.fit_width = false;
        cx.notify();
    }

    fn fit_width(&mut self, _: &FitWidth, _: &mut Window, cx: &mut Context<Self>) {
        self.fit_width = true;
        cx.notify();
    }

    fn toggle_ink_mode(&mut self, _: &ToggleInkMode, _: &mut Window, cx: &mut Context<Self>) {
        match self.annotation_mode {
            AnnotationMode::None => {
                self.annotation_mode = AnnotationMode::Ink;
                self.ink.borrow_mut().clear();
            }
            AnnotationMode::Ink => {
                self.annotation_mode = AnnotationMode::None;
                self.ink.borrow_mut().clear();
            }
            AnnotationMode::Select => {
                self.annotation_mode = AnnotationMode::Ink;
                self.selected_annotation = None;
                self.page_annotations.clear();
                self.ink.borrow_mut().clear();
            }
        }
        cx.notify();
    }

    fn cancel_annotation(&mut self, _: &CancelAnnotation, _: &mut Window, cx: &mut Context<Self>) {
        self.annotation_mode = AnnotationMode::None;
        self.ink.borrow_mut().clear();
        cx.notify();
    }

    fn save_annotation(
        &mut self,
        _: &SaveAnnotation,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        tracing::warn!("=== SAVE ANNOTATION CALLED ===");
        let strokes = {
            let ink = self.ink.borrow();
            if ink.finished_strokes.is_empty() {
                tracing::warn!("No strokes to save!");
                self.last_error = Some("No strokes to save".to_string());
                cx.notify();
                return;
            }
            ink.finished_strokes.clone()
        };

        tracing::warn!("Number of strokes: {}", strokes.len());

        // Get the current page info
        let page = &self.document.summary.pages[self.current_page];
        tracing::warn!("Page dimensions: {}x{}", page.width, page.height);

        // Convert unzoomed page-local preview coordinates (zoom = 1.0) to PDF coordinates
        let mut builder = InkAnnotationBuilder::new();
        builder.set_color(self.ink_color.0, self.ink_color.1, self.ink_color.2);
        builder.set_width(self.ink_width);

        for (stroke_idx, stroke) in strokes.iter().enumerate() {
            tracing::warn!("Stroke {}: {} points", stroke_idx, stroke.len());
            if let Some(first) = stroke.first() {
                tracing::warn!("  Unzoomed coords - first: ({}, {})", first.0, first.1);
            }

            let pdf_stroke: Vec<(f64, f64)> = stroke
                .iter()
                .map(|&(unzoomed_x, unzoomed_y)| {
                    self.screen_to_pdf(unzoomed_x, unzoomed_y, page, 1.0)
                })
                .collect();

            if let Some(first) = pdf_stroke.first() {
                tracing::warn!("  PDF coords - first: ({}, {})", first.0, first.1);
            }

            if !pdf_stroke.is_empty() {
                builder.add_stroke(pdf_stroke);
            }
        }

        match builder.build() {
            Some((annot_dict, appearance)) => {
                tracing::warn!(
                    "Built annotation, appearance size: {} bytes",
                    appearance.len()
                );
                // Save to file
                if let Err(e) = self.save_to_file(&annot_dict, &appearance) {
                    tracing::error!("Save failed: {}", e);
                    self.last_error = Some(format!("Failed to save: {}", e));
                } else {
                    tracing::warn!("Save successful!");
                    // Success - exit ink mode and reload
                    self.annotation_mode = AnnotationMode::None;
                    self.ink.borrow_mut().clear();
                    self.last_error = self
                        .reload_document()
                        .err()
                        .map(|e| format!("Saved, but failed to reload PDF: {e}"));
                }
            }
            None => {
                tracing::error!("Failed to build annotation");
                self.last_error = Some("Failed to build annotation".to_string());
            }
        }
        cx.notify();
    }

    fn screen_to_pdf(
        &self,
        screen_x: f32,
        screen_y: f32,
        page: &crate::document::PageSummary,
        zoom: f32,
    ) -> (f64, f64) {
        // Screen coordinates should be relative to the page_container div
        // The image fills the container, so coords should map directly
        // Scale factor: DPI / 72.0 * zoom
        let scale = PREVIEW_DPI / 72.0 * zoom;

        tracing::warn!(
            "  screen_to_pdf: screen=({}, {}), scale={}, page_size=({}, {})",
            screen_x,
            screen_y,
            scale,
            page.width,
            page.height
        );
        tracing::warn!(
            "  image_size=({}, {})",
            self.current_image_width,
            self.current_image_height
        );

        // Check if click is within image bounds
        if screen_x < 0.0
            || screen_x > self.current_image_width
            || screen_y < 0.0
            || screen_y > self.current_image_height
        {
            tracing::warn!("  WARNING: Click outside image bounds!");
        }

        // Convert to PDF coordinates
        // PDF origin is bottom-left, screen origin is top-left
        let pdf_x = (screen_x / scale) as f64;
        let pdf_y = ((page.height as f32) - (screen_y / scale)) as f64;

        tracing::warn!("  -> pdf=({}, {})", pdf_x, pdf_y);

        (pdf_x, pdf_y)
    }

    fn save_to_file(&self, annot_dict: &InkAnnotDict, appearance: &[u8]) -> Result<(), SaveError> {
        let page_index = self.current_page;
        self.document.save_incremental_update(|writer| {
            writer.add_ink_annotation_to_page(page_index, annot_dict, appearance)
        })
    }

    fn add_watermark(&mut self, _: &AddWatermark, _: &mut Window, cx: &mut Context<Self>) {
        self.add_stamp("WATERMARK", 48.0, (0.7, 0.7, 0.7), cx);
    }

    fn add_draft_stamp(&mut self, _: &AddDraftStamp, _: &mut Window, cx: &mut Context<Self>) {
        self.add_stamp("DRAFT", 72.0, (1.0, 0.0, 0.0), cx);
    }

    fn add_confidential_stamp(
        &mut self,
        _: &AddConfidentialStamp,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.add_stamp("CONFIDENTIAL", 48.0, (1.0, 0.0, 0.0), cx);
    }

    fn add_stamp(&mut self, text: &str, size: f64, color: (f64, f64, f64), cx: &mut Context<Self>) {
        tracing::info!("Adding stamp '{}' to page {}", text, self.current_page);

        // Get page dimensions
        let page = &self.document.summary.pages[self.current_page];

        // Position stamp in center of page
        let x = (page.width / 2.0) - 100.0; // Rough centering
        let y = page.height / 2.0;

        // Create stamp item
        let stamp = zpdf::StampItem::Text {
            text: text.to_string(),
            x,
            y,
            font: "Helvetica-Bold".to_string(),
            size,
            color,
        };

        if let Err(message) = commit_stamp(
            &self.document,
            self.current_page,
            stamp,
            &self.edit_buffer,
            &self.ink.borrow(),
        ) {
            self.last_error = Some(message);
            cx.notify();
            return;
        }

        tracing::info!("Stamp applied successfully!");

        let reload_error = self.reload_document().err();
        self.last_error = Some(format!(
            "✓ Added '{}' stamp to page {}",
            text,
            self.current_page + 1
        ));
        if let Some(e) = reload_error {
            self.last_error = Some(format!("Stamp saved, but failed to reload PDF: {e}"));
        } else if self.annotation_mode == AnnotationMode::Select {
            self.load_page_annotations(cx);
        }
        cx.notify();
    }

    fn handle_ink_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.annotation_mode != AnnotationMode::Ink {
            return;
        }
        let zoom = self.effective_zoom(window).max(MIN_ZOOM);
        let (started, report_limit) = {
            let mut ink = self.ink.borrow_mut();
            let origin = ink.page_origin();
            let unzoomed = (
                f32::from(event.position.x - origin.x) / zoom,
                f32::from(event.position.y - origin.y) / zoom,
            );
            let started = ink.begin_stroke(unzoomed);
            let report_limit = if started {
                false
            } else {
                let first = !ink.page_limit_reported;
                ink.page_limit_reported = true;
                first
            };
            (started, report_limit)
        };
        if started {
            cx.notify();
        } else if report_limit || self.last_error.is_none() {
            self.last_error = Some(format!(
                "Ink point limit reached for this page ({MAX_INK_POINTS_PER_PAGE} points)"
            ));
            cx.notify();
        }
    }

    fn handle_ink_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.annotation_mode != AnnotationMode::Ink {
            return;
        }
        let zoom = self.effective_zoom(window).max(MIN_ZOOM);
        let result = {
            let mut ink = self.ink.borrow_mut();
            let origin = ink.page_origin();
            let unzoomed = (
                f32::from(event.position.x - origin.x) / zoom,
                f32::from(event.position.y - origin.y) / zoom,
            );
            ink.push_point(unzoomed, zoom)
        };
        match result {
            InkPointResult::Added => cx.notify(),
            InkPointResult::PageLimitReached => {
                self.last_error = Some(format!(
                    "Ink point limit reached for this page ({MAX_INK_POINTS_PER_PAGE} points)"
                ));
                cx.notify();
            }
            InkPointResult::StrokeLimitReached | InkPointResult::Ignored => {}
        }
    }

    fn handle_ink_mouse_up(&mut self, _event: &MouseUpEvent, cx: &mut Context<Self>) {
        if self.annotation_mode != AnnotationMode::Ink {
            return;
        }
        if self.ink.borrow_mut().finish_stroke() {
            cx.notify();
        }
    }

    // ========== Selection Mode Methods ==========

    fn toggle_select_mode(&mut self, cx: &mut Context<Self>) {
        match self.annotation_mode {
            AnnotationMode::Select => {
                self.annotation_mode = AnnotationMode::None;
                self.selected_annotation = None;
                self.page_annotations.clear();
            }
            _ => {
                self.annotation_mode = AnnotationMode::Select;
                self.load_page_annotations(cx);
            }
        }
        cx.notify();
    }

    fn load_page_annotations(&mut self, _cx: &mut Context<Self>) {
        self.page_annotations.clear();

        // Parse annotations from current page
        let page_result = self.document.document().page(self.current_page);
        if let Ok(page) = page_result {
            let file = self.document.document().file();

            // Get annotations for this page
            for &annot_id in &page.annots {
                if let Ok(annot_obj) = file.resolve(annot_id) {
                    if let Ok(annot_dict) = annot_obj.as_dict() {
                        // Parse subtype
                        let subtype = annot_dict
                            .get_name("Subtype")
                            .unwrap_or("Unknown")
                            .to_string();

                        // Parse rect
                        if let Some(PdfObject::Array(rect_arr)) = annot_dict.get("Rect") {
                            if rect_arr.len() == 4 {
                                let x0 = match &rect_arr[0] {
                                    PdfObject::Real(x) => *x,
                                    PdfObject::Integer(x) => *x as f64,
                                    _ => continue,
                                };
                                let y0 = match &rect_arr[1] {
                                    PdfObject::Real(y) => *y,
                                    PdfObject::Integer(y) => *y as f64,
                                    _ => continue,
                                };
                                let x1 = match &rect_arr[2] {
                                    PdfObject::Real(x) => *x,
                                    PdfObject::Integer(x) => *x as f64,
                                    _ => continue,
                                };
                                let y1 = match &rect_arr[3] {
                                    PdfObject::Real(y) => *y,
                                    PdfObject::Integer(y) => *y as f64,
                                    _ => continue,
                                };

                                let rect = Rect { x0, y0, x1, y1 };

                                self.page_annotations.push(EditableAnnotation {
                                    object_id: annot_id,
                                    page_index: self.current_page,
                                    subtype,
                                    original_rect: rect,
                                    current_rect: rect,
                                });
                            }
                        }
                    }
                }
            }
        }

        tracing::info!(
            "Loaded {} annotations for page {}",
            self.page_annotations.len(),
            self.current_page
        );
    }

    fn hit_test(
        &self,
        screen_x: f32,
        screen_y: f32,
        page: &PageSummary,
        zoom: f32,
    ) -> HitTestResult {
        // Convert screen to PDF coordinates
        let (pdf_x, pdf_y) = self.screen_to_pdf(screen_x, screen_y, page, zoom);

        // Test annotation bodies (rect contains point)
        for annot in &self.page_annotations {
            let rect = &annot.current_rect;
            if pdf_x >= rect.x0 && pdf_x <= rect.x1 && pdf_y >= rect.y0 && pdf_y <= rect.y1 {
                return HitTestResult::AnnotationBody {
                    annotation_id: annot.object_id,
                };
            }
        }

        HitTestResult::None
    }

    fn handle_select_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.annotation_mode != AnnotationMode::Select {
            return;
        }

        let page = &self.document.summary.pages[self.current_page];
        let zoom = self.effective_zoom(window);

        match self.hit_test(event.position.x.into(), event.position.y.into(), page, zoom) {
            HitTestResult::AnnotationBody { annotation_id } => {
                self.selected_annotation = Some(annotation_id);

                // Find the annotation to get its rect
                if let Some(annot) = self
                    .page_annotations
                    .iter()
                    .find(|a| a.object_id == annotation_id)
                {
                    self.drag_state = Some(DragState::MovingAnnotation {
                        annotation_id,
                        start_screen_pos: (event.position.x.into(), event.position.y.into()),
                        start_pdf_rect: annot.current_rect,
                    });
                }
            }
            HitTestResult::None => {
                self.selected_annotation = None;
                self.drag_state = None;
            }
        }

        cx.notify();
    }

    fn handle_select_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.annotation_mode != AnnotationMode::Select {
            return;
        }

        if let Some(DragState::MovingAnnotation {
            annotation_id,
            start_screen_pos,
            start_pdf_rect,
        }) = &self.drag_state
        {
            let _page = &self.document.summary.pages[self.current_page];
            let zoom = self.effective_zoom(window);
            let scale = (PREVIEW_DPI / 72.0) * zoom;

            // Calculate screen delta (Pixels to f32)
            let screen_dx: f32 = (event.position.x - px(start_screen_pos.0)).into();
            let screen_dy: f32 = (event.position.y - px(start_screen_pos.1)).into();

            // Convert to PDF delta
            let pdf_dx = (screen_dx / scale) as f64;
            let pdf_dy = -((screen_dy / scale) as f64); // Negative because PDF Y increases upward

            // Update annotation's current rect
            if let Some(annot) = self
                .page_annotations
                .iter_mut()
                .find(|a| a.object_id == *annotation_id)
            {
                annot.current_rect = Rect {
                    x0: start_pdf_rect.x0 + pdf_dx,
                    y0: start_pdf_rect.y0 + pdf_dy,
                    x1: start_pdf_rect.x1 + pdf_dx,
                    y1: start_pdf_rect.y1 + pdf_dy,
                };
            }

            cx.notify();
        }
    }

    fn handle_select_mouse_up(&mut self, _event: &MouseUpEvent, cx: &mut Context<Self>) {
        if self.annotation_mode != AnnotationMode::Select {
            return;
        }

        if let Some(DragState::MovingAnnotation { annotation_id, .. }) = self.drag_state.take() {
            // Find the annotation's final rect
            if let Some(annot) = self
                .page_annotations
                .iter()
                .find(|a| a.object_id == annotation_id)
            {
                // Add to edit buffer
                self.edit_buffer.add(EditOperation::Move {
                    object_id: annotation_id,
                    page_index: self.current_page,
                    new_rect: annot.current_rect,
                });

                self.last_error = Some("Moved annotation (press Ctrl+S to save)".to_string());
            }
        }

        cx.notify();
    }

    fn delete_selected_annotation(&mut self, cx: &mut Context<Self>) {
        if let Some(selected_id) = self.selected_annotation {
            // Add delete operation to buffer
            self.edit_buffer.add(EditOperation::Delete {
                object_id: selected_id,
                page_index: self.current_page,
            });

            // Remove from display
            self.page_annotations.retain(|a| a.object_id != selected_id);
            self.selected_annotation = None;

            self.last_error = Some("Deleted annotation (press Ctrl+S to save)".to_string());
            cx.notify();
        }
    }

    fn save_edits(&mut self, cx: &mut Context<Self>) {
        if self.edit_buffer.is_empty() {
            self.last_error = Some("No edits to save".to_string());
            cx.notify();
            return;
        }

        let num_edits = match commit_buffered_edits(&self.document, &mut self.edit_buffer) {
            Ok(num_edits) => num_edits,
            Err(e) => {
                self.last_error = Some(format!("Failed to save edits: {}", e));
                cx.notify();
                return;
            }
        };

        let reload_error = self.reload_document().err();

        self.last_error = Some(format!("✓ Saved {} edit(s)", num_edits));

        if let Some(e) = reload_error {
            self.last_error = Some(format!("Edits saved, but failed to reload PDF: {e}"));
        } else {
            self.load_page_annotations(cx);
        }
        cx.notify();
    }

    fn effective_zoom(&self, window: &Window) -> f32 {
        if self.fit_width {
            self.fit_width_zoom(window)
        } else {
            self.zoom
        }
    }

    fn fit_width_zoom(&self, window: &Window) -> f32 {
        let Some(preview) = self.page_cache.get(&self.current_page) else {
            return self.zoom;
        };

        let viewport_width = f32::from(window.viewport_size().width);
        let usable_width = (viewport_width - SIDEBAR_WIDTH - PAGE_VIEWPORT_CHROME).max(320.0);
        (usable_width / preview.pixel_width).clamp(MIN_ZOOM, MAX_ZOOM)
    }

    fn ensure_page_rendered(&mut self, index: usize) {
        if index >= self.document.summary.page_count || self.page_cache.contains_key(&index) {
            return;
        }

        match self
            .document
            .render_page_preview(index, PREVIEW_DPI, &mut self.gpu_context)
        {
            Ok(preview) => {
                self.page_cache.insert(index, preview);
                self.last_error = None;
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
            }
        }
    }

    fn cached_preview_bytes(&self) -> u64 {
        self.page_cache
            .values()
            .map(|preview| preview.pixel_width as u64 * preview.pixel_height as u64 * 4)
            .sum()
    }

    fn estimated_preview_bytes(&self, index: usize) -> u64 {
        let page = &self.document.summary.pages[index];
        let scale = PREVIEW_DPI as f64 / 72.0;
        let width = (page.width * scale).ceil().max(1.0) as u64;
        let height = (page.height * scale).ceil().max(1.0) as u64;
        width.saturating_mul(height).saturating_mul(4)
    }

    fn prefetch_nearby_pages(&mut self) {
        let page_count = self.document.summary.page_count;
        if page_count == 0 {
            return;
        }

        let previous = self.current_page.saturating_sub(1);
        let next = (self.current_page + 1).min(page_count - 1);

        // RenderImage owns the full CPU/GPU-ready page pixels. Retaining every
        // page ever visited made memory grow with document length; keep only the
        // navigation working set.
        self.page_cache
            .retain(|&index, _| index == self.current_page || index == previous || index == next);

        self.ensure_page_rendered(self.current_page);
        while self.cached_preview_bytes() > MAX_PREVIEW_CACHE_BYTES && self.page_cache.len() > 1 {
            let victim = self
                .page_cache
                .keys()
                .copied()
                .filter(|&index| index != self.current_page)
                .max_by_key(|&index| index.abs_diff(self.current_page));
            let Some(victim) = victim else { break };
            self.page_cache.remove(&victim);
        }
        for index in [previous, next] {
            if index == self.current_page || self.page_cache.contains_key(&index) {
                continue;
            }
            if self
                .cached_preview_bytes()
                .saturating_add(self.estimated_preview_bytes(index))
                <= MAX_PREVIEW_CACHE_BYTES
            {
                self.ensure_page_rendered(index);
            }
        }
    }

    fn button_colors(active: bool) -> ButtonPalette {
        if active {
            (0xcaa757, 0xe2c486, 0x221910)
        } else {
            (0x222a26, 0x39453f, 0xece6db)
        }
    }

    fn tool_button(
        &self,
        id: impl Into<String>,
        label: impl Into<String>,
        active: bool,
    ) -> gpui::Stateful<gpui::Div> {
        let (bg, border, text) = Self::button_colors(active);

        div()
            .id(id.into())
            .px_3()
            .py_2()
            .rounded_lg()
            .bg(rgb(bg))
            .border_1()
            .border_color(rgb(border))
            .text_sm()
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(text))
            .cursor_pointer()
            .hover(move |style| style.bg(rgb(border)))
            .child(label.into())
    }

    fn stat_chip(
        &self,
        id: impl Into<String>,
        label: impl Into<String>,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id.into())
            .px_3()
            .py_1()
            .rounded_full()
            .bg(rgb(0x1f2823))
            .border_1()
            .border_color(rgb(0x364239))
            .text_xs()
            .text_color(rgb(0xcabfae))
            .child(label.into())
    }

    fn page_list_item(&self, page: &PageSummary) -> gpui::Stateful<gpui::Div> {
        let active = page.index == self.current_page;
        let bg = if active { rgb(0xcaa757) } else { rgb(0x161d1a) };
        let border = if active { rgb(0xe5c989) } else { rgb(0x2e3932) };
        let title = if active { rgb(0x221910) } else { rgb(0xf4eee2) };
        let detail = if active { rgb(0x523717) } else { rgb(0xa29d90) };

        div()
            .id(format!("page-{}", page.index))
            .flex()
            .flex_col()
            .gap_1()
            .p_3()
            .rounded_xl()
            .bg(bg)
            .border_1()
            .border_color(border)
            .cursor_pointer()
            .hover(move |style| style.border_color(rgb(0xcaa757)))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .font_weight(FontWeight::BOLD)
                            .text_color(title)
                            .child(format!("Page {}", page.index + 1)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(detail)
                            .child(format!("{:.0} pt", page.height)),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(detail)
                    .child(format!("{:.0} x {:.0} pt", page.width, page.height)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(detail)
                    .child(format!("rotation {}", page.rotate)),
            )
    }
}

impl Focusable for Viewer {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Viewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.prefetch_nearby_pages();

        let page = &self.document.summary.pages[self.current_page];
        let zoom = self.effective_zoom(window);
        let zoom_pct = zoom * 100.0;
        let document_name = self.document_name();
        let document_path = self.document_path_label();
        let version = self.version_label();
        let page_items = self
            .document
            .summary
            .pages
            .iter()
            .map(|page| {
                let page_index = page.index;
                self.page_list_item(page)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_page(page_index, cx);
                    }))
            })
            .collect::<Vec<_>>();

        window.set_window_title(&format!(
            "{document_name} - page {}/{} - {:.0}%",
            self.current_page + 1,
            self.document.summary.page_count,
            zoom_pct
        ));

        let page_surface = match self.page_cache.get(&self.current_page) {
            Some(preview) => {
                let width = preview.pixel_width * zoom;
                let height = preview.pixel_height * zoom;

                // Track current image dimensions for coordinate conversion
                self.current_image_width = width;
                self.current_image_height = height;

                let page_container = div()
                    .bg(rgb(0xffffff))
                    .border_1()
                    .border_color(rgb(0xd8d0c2))
                    .shadow_lg()
                    .relative() // Make container positioned for absolute children
                    .child(
                        img(preview.image.clone())
                            .w(px(width))
                            .h(px(height))
                            .object_fit(gpui::ObjectFit::Fill),
                    );

                // Add stroke overlay when in ink mode
                let page_container = if self.annotation_mode == AnnotationMode::Ink {
                    let ink_overlay = Rc::clone(&self.ink);
                    let stroke_width =
                        (self.ink_width as f32 * (PREVIEW_DPI / 72.0) * zoom).max(1.0);
                    let stroke_color = Rgba {
                        r: self.ink_color.0 as f32,
                        g: self.ink_color.1 as f32,
                        b: self.ink_color.2 as f32,
                        a: 1.0,
                    };
                    let ink_canvas = canvas(
                        move |bounds, _window, _cx| {
                            let mut overlay = ink_overlay.borrow_mut();
                            overlay.set_page_origin(bounds.origin);
                            let transform =
                                InkCanvasTransform::new(zoom, bounds.origin, stroke_width);
                            overlay.prepare_paint_paths(transform)
                        },
                        move |_bounds, batch, window, _cx| {
                            for stroke_paths in batch.finished {
                                for path in stroke_paths.iter() {
                                    window.paint_path(path.clone(), stroke_color);
                                }
                            }
                            for chunk_paths in batch.active_chunks {
                                for path in chunk_paths.iter() {
                                    window.paint_path(path.clone(), stroke_color);
                                }
                            }
                            if let Some(tail_paths) = batch.active_tail {
                                for path in tail_paths.iter() {
                                    window.paint_path(path.clone(), stroke_color);
                                }
                            }
                        },
                    )
                    .absolute()
                    .inset_0();

                    page_container.child(ink_canvas)
                } else if self.annotation_mode == AnnotationMode::Select {
                    let mut container = page_container;

                    // Render selection highlight for selected annotation
                    if let Some(selected_id) = self.selected_annotation {
                        if let Some(annot) = self
                            .page_annotations
                            .iter()
                            .find(|a| a.object_id == selected_id)
                        {
                            let scale = (PREVIEW_DPI / 72.0) * zoom;
                            let screen_x0 = (annot.current_rect.x0 * scale as f64) as f32;
                            let screen_y0 =
                                ((page.height - annot.current_rect.y1) * scale as f64) as f32;
                            let screen_width = ((annot.current_rect.x1 - annot.current_rect.x0)
                                * scale as f64)
                                as f32;
                            let screen_height = ((annot.current_rect.y1 - annot.current_rect.y0)
                                * scale as f64)
                                as f32;

                            // Blue selection border
                            container = container.child(
                                div()
                                    .absolute()
                                    .left(px(screen_x0))
                                    .top(px(screen_y0))
                                    .w(px(screen_width))
                                    .h(px(screen_height))
                                    .border_2()
                                    .border_color(rgb(0x4A90E2)),
                            );
                        }
                    }

                    container
                } else {
                    page_container
                };

                // Add mouse handlers when in ink mode
                let page_container = if self.annotation_mode == AnnotationMode::Ink {
                    page_container
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event, window, cx| {
                                this.handle_ink_mouse_down(event, window, cx);
                            }),
                        )
                        .on_mouse_move(cx.listener(|this, event, window, cx| {
                            this.handle_ink_mouse_move(event, window, cx);
                        }))
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|this, event, _, cx| {
                                this.handle_ink_mouse_up(event, cx);
                            }),
                        )
                } else if self.annotation_mode == AnnotationMode::Select {
                    page_container
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event, window, cx| {
                                this.handle_select_mouse_down(event, window, cx);
                            }),
                        )
                        .on_mouse_move(cx.listener(|this, event, window, cx| {
                            this.handle_select_mouse_move(event, window, cx);
                        }))
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|this, event, _, cx| {
                                this.handle_select_mouse_up(event, cx);
                            }),
                        )
                } else {
                    page_container
                };

                div()
                    .flex()
                    .justify_center()
                    .w_full()
                    .child(
                        div()
                            .p_4()
                            .rounded_2xl()
                            .bg(rgb(0xd7cfbe))
                            .border_1()
                            .border_color(rgb(0xbeb29d))
                            .shadow_lg()
                            .child(page_container),
                    )
                    .into_any_element()
            }
            None => {
                let message = self
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "page preview is not available yet".to_string());

                div()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .items_center()
                    .gap_3()
                    .size_full()
                    .rounded_2xl()
                    .bg(rgb(0xe5dccd))
                    .border_1()
                    .border_color(rgb(0xd0c5b4))
                    .text_color(rgb(0x5d5549))
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::BOLD)
                            .child("Preview unavailable"),
                    )
                    .child(div().text_sm().child(message))
                    .into_any_element()
            }
        };

        div()
            .id("pdf-viewer")
            .key_context("PdfViewer")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::next_page))
            .on_action(cx.listener(Self::previous_page))
            .on_action(cx.listener(Self::first_page))
            .on_action(cx.listener(Self::last_page))
            .on_action(cx.listener(Self::zoom_in))
            .on_action(cx.listener(Self::zoom_out))
            .on_action(cx.listener(Self::actual_size))
            .on_action(cx.listener(Self::fit_width))
            .on_action(cx.listener(Self::toggle_ink_mode))
            .on_action(cx.listener(Self::save_annotation))
            .on_action(cx.listener(Self::cancel_annotation))
            .on_action(cx.listener(Self::add_watermark))
            .on_action(cx.listener(Self::add_draft_stamp))
            .on_action(cx.listener(Self::add_confidential_stamp))
            .on_action(cx.listener(|this, _: &ToggleSelectMode, _, cx| {
                this.toggle_select_mode(cx);
            }))
            .on_action(cx.listener(|this, _: &SaveEdits, _, cx| {
                this.save_edits(cx);
            }))
            .on_action(cx.listener(|this, _: &DeleteSelected, _, cx| {
                this.delete_selected_annotation(cx);
            }))
            .size_full()
            .flex()
            .bg(rgb(0x0d1210))
            .text_color(rgb(0xf2ecdf))
            .child(
                div()
                    .w(px(SIDEBAR_WIDTH))
                    .h_full()
                    .flex()
                    .flex_col()
                    .bg(rgb(0x111815))
                    .border_r_1()
                    .border_color(rgb(0x27322c))
                    .child(
                        div()
                            .p_5()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .border_b_1()
                            .border_color(rgb(0x27322c))
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_xl()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(rgb(0xf7f1e6))
                                                    .child("zpdf"),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(rgb(0x9b9b8f))
                                                    .child("Desktop reader"),
                                            ),
                                    )
                                    .child(self.stat_chip("doc-version", version.clone())),
                            )
                            .child(
                                div()
                                    .p_4()
                                    .rounded_2xl()
                                    .bg(rgb(0x171f1b))
                                    .border_1()
                                    .border_color(rgb(0x2b3730))
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div().text_sm().text_color(rgb(0x8d897d)).child("Document"),
                                    )
                                    .child(
                                        div()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(0xf5efe4))
                                            .child(document_name.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(rgb(0xa9a292))
                                            .child(document_path),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .gap_2()
                                            .flex_wrap()
                                            .child(self.stat_chip(
                                                "page-count",
                                                format!(
                                                    "{} pages",
                                                    self.document.summary.page_count
                                                ),
                                            ))
                                            .child(self.stat_chip(
                                                "active-page",
                                                format!("Page {}", self.current_page + 1),
                                            )),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("page-sidebar-scroll")
                            .flex_1()
                            .overflow_y_scroll()
                            .p_4()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .px_1()
                                            .pb_2()
                                            .text_sm()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(0xbab09f))
                                            .child("Pages"),
                                    )
                                    .children(page_items),
                            ),
                    )
                    .child(
                        div().p_4().border_t_1().border_color(rgb(0x27322c)).child(
                            div()
                                .p_4()
                                .rounded_2xl()
                                .bg(rgb(0x151d19))
                                .border_1()
                                .border_color(rgb(0x2b3730))
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(0xefe7da))
                                        .child("Shortcuts"),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(rgb(0xa9a292))
                                        .child("j / k switch pages"),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(rgb(0xa9a292))
                                        .child("+ / - adjust zoom"),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(rgb(0xa9a292))
                                        .child("f fit width, 0 actual size"),
                                ),
                        ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .bg(rgb(0x111613))
                    .child(
                        div()
                            .h(px(56.0))
                            .px_4()
                            .flex()
                            .items_center()
                            .justify_between()
                            .bg(rgb(0x101513))
                            .border_b_1()
                            .border_color(rgb(0x27322c))
                            .child(
                                div()
                                    .flex_1()
                                    .h_full()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .on_mouse_down(MouseButton::Left, |_event, window, _cx| {
                                        window.start_window_move();
                                    })
                                    .on_mouse_down(MouseButton::Right, |event, window, _cx| {
                                        window.show_window_menu(event.position);
                                    })
                                    .child(div().size(px(12.0)).rounded_full().bg(rgb(0xcaa757)))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(rgb(0xf7f1e6))
                                                    .child(document_name),
                                            )
                                            .child(
                                                div().text_sm().text_color(rgb(0x9f9a8e)).child(
                                                    format!(
                                                        "{} • page {}/{}",
                                                        version,
                                                        self.current_page + 1,
                                                        self.document.summary.page_count
                                                    ),
                                                ),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .child(self.stat_chip(
                                        "titlebar-page-size",
                                        format!("{:.0} x {:.0} pt", page.width, page.height),
                                    ))
                                    .child(self.stat_chip(
                                        "titlebar-zoom-mode",
                                        if self.fit_width {
                                            "Fit width".to_string()
                                        } else {
                                            "Actual zoom".to_string()
                                        },
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .px_4()
                            .py_3()
                            .flex()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .bg(rgb(0x171e1b))
                            .border_b_1()
                            .border_color(rgb(0x27322c))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(self.tool_button("first-page", "|<", false).on_click(
                                        cx.listener(|this, _, window, cx| {
                                            this.first_page(&FirstPage, window, cx)
                                        }),
                                    ))
                                    .child(self.tool_button("prev-page", "Prev", false).on_click(
                                        cx.listener(|this, _, window, cx| {
                                            this.previous_page(&PreviousPage, window, cx)
                                        }),
                                    ))
                                    .child(div().px_3().text_sm().text_color(rgb(0xbfb5a5)).child(
                                        format!(
                                            "Page {} / {}",
                                            self.current_page + 1,
                                            self.document.summary.page_count
                                        ),
                                    ))
                                    .child(self.tool_button("next-page", "Next", false).on_click(
                                        cx.listener(|this, _, window, cx| {
                                            this.next_page(&NextPage, window, cx)
                                        }),
                                    ))
                                    .child(self.tool_button("last-page", ">|", false).on_click(
                                        cx.listener(|this, _, window, cx| {
                                            this.last_page(&LastPage, window, cx)
                                        }),
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(self.tool_button("zoom-out", "-", false).on_click(
                                        cx.listener(|this, _, window, cx| {
                                            this.zoom_out(&ZoomOut, window, cx)
                                        }),
                                    ))
                                    .child(
                                        div()
                                            .px_3()
                                            .text_sm()
                                            .text_color(rgb(0xbfb5a5))
                                            .child(format!("{zoom_pct:.0}%")),
                                    )
                                    .child(self.tool_button("zoom-in", "+", false).on_click(
                                        cx.listener(|this, _, window, cx| {
                                            this.zoom_in(&ZoomIn, window, cx)
                                        }),
                                    ))
                                    .child(
                                        self.tool_button("actual-size", "100%", !self.fit_width)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.actual_size(&ActualSize, window, cx)
                                            })),
                                    )
                                    .child(
                                        self.tool_button("fit-width", "Fit width", self.fit_width)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.fit_width(&FitWidth, window, cx)
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        self.tool_button(
                                            "ink-mode",
                                            "✏ Ink",
                                            self.annotation_mode == AnnotationMode::Ink,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.toggle_ink_mode(&ToggleInkMode, window, cx)
                                            }),
                                        ),
                                    )
                                    .child(
                                        self.tool_button(
                                            "select-mode",
                                            "🖱 Select",
                                            self.annotation_mode == AnnotationMode::Select,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.toggle_select_mode(cx)
                                            }),
                                        ),
                                    )
                                    .when(
                                        self.annotation_mode == AnnotationMode::Ink,
                                        |container| {
                                            container
                                                .child(
                                                    div()
                                                        .px_3()
                                                        .text_sm()
                                                        .text_color(rgb(0xbfb5a5))
                                                        .child(format!(
                                                            "{} stroke(s)",
                                                            self.ink
                                                                .borrow()
                                                                .finished_stroke_count()
                                                        )),
                                                )
                                                .child(
                                                    self.tool_button(
                                                        "save-annotation",
                                                        "Save",
                                                        false,
                                                    )
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.save_annotation(
                                                            &SaveAnnotation,
                                                            window,
                                                            cx,
                                                        )
                                                    })),
                                                )
                                                .child(
                                                    self.tool_button(
                                                        "cancel-annotation",
                                                        "Cancel",
                                                        false,
                                                    )
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.cancel_annotation(
                                                            &CancelAnnotation,
                                                            window,
                                                            cx,
                                                        )
                                                    })),
                                                )
                                        },
                                    )
                                    .when(
                                        self.annotation_mode == AnnotationMode::Select,
                                        |container| {
                                            container
                                                .child(
                                                    div()
                                                        .px_3()
                                                        .text_sm()
                                                        .text_color(rgb(0xbfb5a5))
                                                        .child(format!(
                                                            "{} annotation(s)",
                                                            self.page_annotations.len()
                                                        )),
                                                )
                                                .when(!self.edit_buffer.is_empty(), |c| {
                                                    c.child(
                                                        div()
                                                            .px_3()
                                                            .text_sm()
                                                            .text_color(rgb(0xff6b35))
                                                            .child(format!(
                                                                "{} edit(s) pending",
                                                                self.edit_buffer.operations.len()
                                                            )),
                                                    )
                                                })
                                        },
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .px_3()
                                            .text_sm()
                                            .text_color(rgb(0xbfb5a5))
                                            .child("Stamps:"),
                                    )
                                    .child(
                                        self.tool_button("watermark", "💧 Water", false).on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.add_watermark(&AddWatermark, window, cx)
                                            }),
                                        ),
                                    )
                                    .child(self.tool_button("draft", "📝 Draft", false).on_click(
                                        cx.listener(|this, _, window, cx| {
                                            this.add_draft_stamp(&AddDraftStamp, window, cx)
                                        }),
                                    ))
                                    .child(
                                        self.tool_button("confidential", "🔒 Conf", false)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.add_confidential_stamp(
                                                    &AddConfidentialStamp,
                                                    window,
                                                    cx,
                                                )
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("page-scroll")
                            .flex_1()
                            .overflow_scroll()
                            .p_6()
                            .bg(rgb(0xc6c0b3))
                            .child(page_surface),
                    )
                    .child(
                        div()
                            .px_4()
                            .py_3()
                            .flex()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .bg(rgb(0xf1eadf))
                            .border_t_1()
                            .border_color(rgb(0xd1c5b4))
                            .child(div().text_sm().text_color(rgb(0x594f43)).child(format!(
                                "Page {} • {:.0} x {:.0} pt • rotate {}",
                                page.index + 1,
                                page.width,
                                page.height,
                                page.rotate
                            )))
                            .child(
                                div().text_sm().text_color(rgb(0x594f43)).child(
                                    stamp_blocker(&self.edit_buffer, &self.ink.borrow())
                                        .unwrap_or("Arrows or j/k to navigate • +/- to zoom"),
                                ),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use zpdf_writer::{AnnotationSpec, DocumentBuilder};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "zpdf-viewer-{label}-{}-{}-{}",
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

    fn pdf_with_square_annot(width: f64, height: f64) -> (Vec<u8>, ObjectId) {
        let mut builder = DocumentBuilder::new();
        builder.add_page(width, height);
        let mut writer = IncrementalWriter::new(builder.build().unwrap()).unwrap();
        let annot_id = writer
            .add_annotation(
                0,
                &AnnotationSpec::Square {
                    rect: Rect::new(20.0, 20.0, 80.0, 80.0),
                    color: (1.0, 0.0, 0.0),
                    interior: None,
                    width: 1.0,
                },
            )
            .unwrap();
        let mut bytes = std::io::Cursor::new(Vec::new());
        writer.write(&mut bytes).unwrap();
        (bytes.into_inner(), annot_id)
    }

    #[test]
    fn commit_buffered_edits_refuses_on_disk_conflict_and_retains_edit_buffer() {
        let dir = TempDir::new("save-conflict");
        let path = dir.0.join("doc.pdf");
        let (version_a, annot_id) = pdf_with_square_annot(300.0, 300.0);
        let (version_b, _) = pdf_with_square_annot(500.0, 400.0);
        std::fs::write(&path, &version_a).unwrap();

        let doc = load_document(path.clone()).unwrap();
        let mut edit_buffer = EditBuffer::default();
        edit_buffer.add(EditOperation::Move {
            object_id: annot_id,
            page_index: 0,
            new_rect: Rect::new(40.0, 40.0, 100.0, 100.0),
        });

        // External process rewrites the PDF on disk before the user saves.
        std::fs::write(&path, &version_b).unwrap();

        let err = commit_buffered_edits(&doc, &mut edit_buffer).unwrap_err();
        assert!(matches!(err, SaveError::FileChangedOnDisk));
        assert_eq!(
            err.to_string(),
            "File changed on disk; reload before saving"
        );
        // External file must remain intact and pending edits must not be lost.
        assert_eq!(std::fs::read(&path).unwrap(), version_b);
        assert_eq!(edit_buffer.operations.len(), 1);
    }

    #[test]
    fn commit_buffered_edits_rejects_missing_annotation_delete_and_retains_buffer() {
        let dir = TempDir::new("missing-delete");
        let path = dir.0.join("doc.pdf");
        let (version_a, _existing_id) = pdf_with_square_annot(300.0, 300.0);
        std::fs::write(&path, &version_a).unwrap();

        let doc = load_document(path.clone()).unwrap();
        let missing_id = ObjectId(999, 0);
        let mut edit_buffer = EditBuffer::default();
        edit_buffer.add(EditOperation::Delete {
            object_id: missing_id,
            page_index: 0,
        });

        let err = commit_buffered_edits(&doc, &mut edit_buffer).unwrap_err();
        assert!(matches!(
            err,
            SaveError::Pdf(zpdf::Error::ObjectNotFound(id)) if id == missing_id
        ));
        assert_eq!(std::fs::read(&path).unwrap(), version_a);
        assert_eq!(edit_buffer.operations.len(), 1);
    }

    #[test]
    fn commit_buffered_edits_saves_and_clears_buffer_when_unchanged() {
        let dir = TempDir::new("save-ok");
        let path = dir.0.join("doc.pdf");
        let (version_a, annot_id) = pdf_with_square_annot(300.0, 300.0);
        std::fs::write(&path, &version_a).unwrap();

        let doc = load_document(path.clone()).unwrap();
        let mut edit_buffer = EditBuffer::default();
        edit_buffer.add(EditOperation::Delete {
            object_id: annot_id,
            page_index: 0,
        });

        let saved = commit_buffered_edits(&doc, &mut edit_buffer).unwrap();
        assert_eq!(saved, 1);
        assert!(edit_buffer.is_empty());

        let reloaded = load_document(path).unwrap();
        assert!(reloaded.document().page(0).unwrap().annots.is_empty());
    }

    #[test]
    fn stamp_preserves_pending_annotation_edits() {
        let dir = TempDir::new("stamp-edits");
        let path = dir.0.join("doc.pdf");
        let (bytes, id) = pdf_with_square_annot(300.0, 300.0);
        std::fs::write(&path, &bytes).unwrap();
        let doc = load_document(path.clone()).unwrap();
        let mut edits = EditBuffer::default();
        edits.add(EditOperation::Delete {
            object_id: id,
            page_index: 0,
        });
        let ink = InkOverlayState::new();

        let result = commit_stamp(&doc, 0, draft_stamp(), &edits, &ink);
        assert_eq!(
            result.unwrap_err(),
            "Save annotation edits with Ctrl/Cmd+S before stamping"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(commit_buffered_edits(&doc, &mut edits).unwrap(), 1);

        let saved = load_document(path.clone()).unwrap();
        commit_stamp(&saved, 0, draft_stamp(), &edits, &ink).unwrap();
        let stamped = load_document(path).unwrap();
        assert_ne!(stamped.content_sha256(), saved.content_sha256());
        assert!(stamped.document().page(0).unwrap().annots.is_empty());
    }

    #[test]
    fn stamp_preserves_unfinished_and_completed_ink() {
        let dir = TempDir::new("stamp-ink");
        let path = dir.0.join("doc.pdf");
        let (bytes, _) = pdf_with_square_annot(300.0, 300.0);
        std::fs::write(&path, &bytes).unwrap();
        let doc = load_document(path.clone()).unwrap();
        let edits = EditBuffer::default();
        let mut ink = InkOverlayState::new();
        assert!(ink.begin_stroke((10.0, 10.0)));
        assert_eq!(ink.push_point((20.0, 30.0), 1.0), InkPointResult::Added);
        assert_eq!(
            commit_stamp(&doc, 0, draft_stamp(), &edits, &ink).unwrap_err(),
            "Save or cancel ink before stamping"
        );
        assert!(ink.finish_stroke());
        assert!(commit_stamp(&doc, 0, draft_stamp(), &edits, &ink).is_err());
        assert_eq!(ink.total_points(), 2);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        ink.clear();
        commit_stamp(&doc, 0, draft_stamp(), &edits, &ink).unwrap();
        assert_ne!(std::fs::read(path).unwrap(), bytes);
    }

    fn draft_stamp() -> zpdf::StampItem {
        zpdf::StampItem::Text {
            text: "DRAFT".into(),
            x: 50.0,
            y: 150.0,
            font: "Helvetica-Bold".into(),
            size: 72.0,
            color: (1.0, 0.0, 0.0),
        }
    }

    #[test]
    fn reload_document_clears_edit_buffer_only_when_content_changed() {
        let dir = TempDir::new("reload-clears-edits");
        let path = dir.0.join("doc.pdf");
        let (version_a, annot_id) = pdf_with_square_annot(300.0, 300.0);
        let (version_b, _) = pdf_with_square_annot(450.0, 350.0);
        std::fs::write(&path, &version_a).unwrap();

        let mut doc = load_document(path.clone()).unwrap();
        let mut current_page = 0;
        let mut page_cache = HashMap::new();
        let mut selected = Some(annot_id);
        let mut drag_state = None;
        let mut page_annotations = Vec::new();
        let mut edit_buffer = EditBuffer::default();
        edit_buffer.add(EditOperation::Move {
            object_id: annot_id,
            page_index: 0,
            new_rect: Rect::new(30.0, 30.0, 90.0, 90.0),
        });
        let ink = Rc::new(RefCell::new(InkOverlayState::new()));
        assert!(ink.borrow_mut().begin_stroke((10.0, 10.0)));
        assert!(ink.borrow_mut().finish_stroke());

        // Reloading unchanged content preserves buffered edits.
        let changed = reload_document_state(
            &mut doc,
            &mut current_page,
            &mut page_cache,
            &mut selected,
            &mut drag_state,
            &mut page_annotations,
            &mut edit_buffer,
            &ink,
        )
        .unwrap();
        assert!(!changed);
        assert_eq!(edit_buffer.operations.len(), 1);
        assert_eq!(ink.borrow().finished_stroke_count(), 1);

        // Once disk content changes (e.g. external rewrite or stamp save),
        // reload_document clears stale edit_buffer and ink strokes.
        std::fs::write(&path, &version_b).unwrap();
        let changed = reload_document_state(
            &mut doc,
            &mut current_page,
            &mut page_cache,
            &mut selected,
            &mut drag_state,
            &mut page_annotations,
            &mut edit_buffer,
            &ink,
        )
        .unwrap();
        assert!(changed);
        assert!(edit_buffer.is_empty());
        assert_eq!(ink.borrow().finished_stroke_count(), 0);
    }

    #[test]
    fn ink_overlay_enforces_per_page_and_per_stroke_point_caps() {
        const { assert!(MAX_INK_POINTS_PER_PAGE >= MAX_INK_POINTS_PER_STROKE) };

        let mut ink = InkOverlayState::with_limits(4, 6);

        // First stroke takes 4 points (hits per-stroke limit).
        assert!(ink.begin_stroke((0.0, 0.0)));
        assert_eq!(ink.push_point((10.0, 0.0), 1.0), InkPointResult::Added);
        assert_eq!(ink.push_point((20.0, 0.0), 1.0), InkPointResult::Added);
        assert_eq!(ink.push_point((30.0, 0.0), 1.0), InkPointResult::Added);
        assert_eq!(
            ink.push_point((40.0, 0.0), 1.0),
            InkPointResult::StrokeLimitReached
        );
        assert!(ink.finish_stroke());
        assert_eq!(ink.total_points(), 4);

        // Second stroke can only add 2 more points before hitting the 6-point page cap.
        assert!(ink.begin_stroke((0.0, 20.0)));
        assert_eq!(ink.push_point((10.0, 20.0), 1.0), InkPointResult::Added);
        assert_eq!(
            ink.push_point((20.0, 20.0), 1.0),
            InkPointResult::PageLimitReached
        );
        // Subsequent mouse-move events during the same drag do not re-emit
        // PageLimitReached once it has already been reported.
        assert_eq!(ink.push_point((30.0, 20.0), 1.0), InkPointResult::Ignored);
        assert_eq!(ink.push_point((40.0, 20.0), 1.0), InkPointResult::Ignored);
        assert!(ink.finish_stroke());
        assert_eq!(ink.total_points(), 6);

        // Starting another stroke after reaching the page cap is refused.
        assert!(!ink.begin_stroke((0.0, 40.0)));
        assert_eq!(ink.total_points(), 6);
        assert_eq!(ink.finished_stroke_count(), 2);

        // Clearing resets the reported-limit flag so a fresh page can draw and report again.
        ink.clear();
        assert!(!ink.page_limit_reported);
        assert!(ink.begin_stroke((0.0, 0.0)));
    }

    #[test]
    fn ink_overlay_caches_finished_strokes_and_invalidates_on_transform_change() {
        let mut ink = InkOverlayState::new();
        let t1 = InkCanvasTransform::new(1.0, point(px(10.0), px(20.0)), 4.0);

        // Draw and finish stroke 1.
        assert!(ink.begin_stroke((0.0, 0.0)));
        assert_eq!(ink.push_point((15.0, 15.0), 1.0), InkPointResult::Added);
        assert!(ink.finish_stroke());

        let batch = ink.prepare_paint_paths(t1);
        assert_eq!(batch.finished.len(), 1);
        assert_eq!(batch.finished[0].len(), 1);
        assert!(!batch.finished[0][0].vertices.is_empty());
        assert!(batch.active_tail.is_none());
        assert_eq!(ink.finished_stroke_builds, 1);

        // While dragging stroke 2, finished stroke 1 must never be rebuilt.
        assert!(ink.begin_stroke((5.0, 5.0)));
        for i in 1..=10 {
            assert_eq!(
                ink.push_point((5.0 + i as f32 * 4.0, 10.0), 1.0),
                InkPointResult::Added
            );
            let drag_batch = ink.prepare_paint_paths(t1);
            assert_eq!(drag_batch.finished.len(), 1);
            assert!(drag_batch.active_tail.is_some());
            assert_eq!(ink.finished_stroke_builds, 1);
        }

        // Finishing stroke 2 builds only stroke 2.
        assert!(ink.finish_stroke());
        let batch = ink.prepare_paint_paths(t1);
        assert_eq!(batch.finished.len(), 2);
        assert_eq!(ink.finished_stroke_builds, 2);

        // Zoom/origin change invalidates and rebuilds cached finished strokes once.
        let t2 = InkCanvasTransform::new(1.5, point(px(25.0), px(30.0)), 6.0);
        let zoomed_batch = ink.prepare_paint_paths(t2);
        assert_eq!(zoomed_batch.finished.len(), 2);
        assert_eq!(ink.finished_stroke_builds, 4);

        // Subsequent frame at the same zoom reuses the rebuilt cache.
        let _ = ink.prepare_paint_paths(t2);
        assert_eq!(ink.finished_stroke_builds, 4);

        // Clearing resets strokes and cached paths.
        ink.clear();
        let empty = ink.prepare_paint_paths(t2);
        assert!(empty.finished.is_empty());
        assert!(empty.active_chunks.is_empty());
        assert!(empty.active_tail.is_none());
    }

    #[test]
    fn ink_stroke_path_builder_handles_single_point_and_chunked_long_strokes() {
        let transform = InkCanvasTransform::new(1.0, point(px(0.0), px(0.0)), 4.0);

        // Single-point tap produces a visible filled dot path.
        let dot_paths = build_stroke_paths(&[(50.0, 60.0)], transform);
        assert_eq!(dot_paths.len(), 1);
        assert!(!dot_paths[0].vertices.is_empty());

        // A stroke fitting in a single chunk produces one path with no junction cap.
        let single_chunk: Vec<(f32, f32)> = (0..INK_STROKE_CHUNK_POINTS)
            .map(|i| (i as f32 * 2.0, 0.0))
            .collect();
        let single_paths = build_stroke_paths(&single_chunk, transform);
        assert_eq!(single_paths.len(), 1);

        // Long stroke exceeding INK_STROKE_CHUNK_POINTS splits cleanly into chunks
        // with a filled round junction cap bridging the 512-point boundary.
        let long_stroke: Vec<(f32, f32)> = (0..(INK_STROKE_CHUNK_POINTS + 100))
            .map(|i| (i as f32 * 2.0, (i % 10) as f32 * 3.0))
            .collect();
        let chunked_paths = build_stroke_paths(&long_stroke, transform);
        assert_eq!(chunked_paths.len(), 3);
        assert!(chunked_paths.iter().all(|p| !p.vertices.is_empty()));

        // Verify the junction cap sits around the shared boundary vertex with
        // radius stroke_width / 2 (2.0 px).
        let junction = long_stroke[INK_STROKE_CHUNK_POINTS - 1];
        let cap_verts = &chunked_paths[1].vertices;
        let min_x = cap_verts
            .iter()
            .map(|v| f32::from(v.xy_position.x))
            .fold(f32::INFINITY, f32::min);
        let max_x = cap_verts
            .iter()
            .map(|v| f32::from(v.xy_position.x))
            .fold(f32::NEG_INFINITY, f32::max);
        let min_y = cap_verts
            .iter()
            .map(|v| f32::from(v.xy_position.y))
            .fold(f32::INFINITY, f32::min);
        let max_y = cap_verts
            .iter()
            .map(|v| f32::from(v.xy_position.y))
            .fold(f32::NEG_INFINITY, f32::max);
        assert!((min_x - (junction.0 - 2.0)).abs() < 0.25);
        assert!((max_x - (junction.0 + 2.0)).abs() < 0.25);
        assert!((min_y - (junction.1 - 2.0)).abs() < 0.25);
        assert!((max_y - (junction.1 + 2.0)).abs() < 0.25);

        // Active strokes crossing the chunk boundary also emit the junction cap.
        let mut ink = InkOverlayState::new();
        assert!(ink.begin_stroke(long_stroke[0]));
        for &pt in &long_stroke[1..] {
            assert_eq!(ink.push_point(pt, 1.0), InkPointResult::Added);
        }
        let batch = ink.prepare_paint_paths(transform);
        assert_eq!(batch.active_chunks.len(), 1);
        assert_eq!(batch.active_chunks[0].len(), 1);
        assert_eq!(batch.active_tail.as_deref().map(<[_]>::len), Some(2));
    }
}
