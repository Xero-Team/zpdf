//! Multilingual scalar authoring through the same coverage provider as rendering.

use super::{DocumentBuilder, EmbeddedFontHandle, PageHandle, ShapedGlyph};
use unicode_script::{Script, UnicodeScript};
use zpdf_core::{Error, Result};
use zpdf_font::system::SubstituteHints;
use zpdf_font::{FontCharacter, FontProvider};

/// Paragraph base direction for BiDi reordering in
/// [`DocumentBuilder::add_shaped_text_with_fonts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextDirection {
    /// Infer paragraph direction from the first strong BiDi character (UAX #9).
    #[default]
    Auto,
    /// Force left-to-right base paragraph direction.
    Ltr,
    /// Force right-to-left base paragraph direction.
    Rtl,
}

/// Options controlling OpenType shaping and BiDi layout in
/// [`DocumentBuilder::add_shaped_text_with_fonts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShapedTextOptions {
    /// Base paragraph direction for Unicode BiDi (UAX #9) reordering.
    pub direction: TextDirection,
}

fn is_variation_selector(ch: char) -> bool {
    matches!(ch as u32, 0xFE00..=0xFE0F | 0xE0100..=0xE01EF)
}

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch as u32,
        0x061C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069
    )
}

fn strong_script(ch: char) -> Option<Script> {
    match ch.script() {
        Script::Common | Script::Inherited | Script::Unknown => None,
        script => Some(script),
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message.into(),
    ))
}

impl DocumentBuilder {
    /// Embed one TTC face as an independent sfnt before ordinary subsetting.
    /// Face indices are validated; table offsets and checksums are rebuilt.
    pub fn embed_composite_font_face(
        &mut self,
        bytes: &[u8],
        face_index: u32,
    ) -> Result<EmbeddedFontHandle> {
        self.embed_composite_font(standalone_face(bytes, face_index)?)
    }

    /// Write horizontal multilingual text with registered coverage selection.
    /// Each chosen face is embedded once and subset at build time. Placement
    /// uses the same rounded 1/1000-em advances written to the PDF width array.
    ///
    /// This scalar authoring API does not perform shaping, bidi reordering or
    /// variation-sequence layout. Unsupported scalars/selectors return an error
    /// before adding page items; existing content is not partially modified.
    #[allow(clippy::too_many_arguments)]
    pub fn add_text_with_fonts(
        &mut self,
        page: PageHandle,
        text: &str,
        x: f64,
        y: f64,
        provider: &FontProvider,
        hints: SubstituteHints,
        size: f64,
        color: (f64, f64, f64),
    ) -> Result<()> {
        if page.0 as usize >= self.pages.len()
            || ![x, y, size, color.0, color.1, color.2]
                .into_iter()
                .all(f64::is_finite)
            || size <= 0.0
        {
            return Err(invalid("invalid page, position, color or font size"));
        }
        let mut selected = Vec::new();
        for ch in text.chars() {
            let mut encoded = [0; 4];
            let character =
                FontCharacter::from_text(ch.encode_utf8(&mut encoded)).ok_or_else(|| {
                    invalid("variation selectors require a positioned-glyph authoring API")
                })?;
            let glyph = provider
                .resolve_character(character, hints)
                .ok_or_else(|| invalid(format!("no registered font covers U+{:04X}", ch as u32)))?;
            selected.push((ch, glyph));
        }
        // Complete coverage validation before computing metrics or embedding;
        // an unsupported suffix needs none of the prefix's layout work.
        let start_fonts = self.embedded_fonts.len();
        let start_faces = self.provider_faces.len();
        let result = (|| {
            let mut runs: Vec<(EmbeddedFontHandle, String, f64)> = Vec::new();
            let mut pen = x;
            // Parse each selected face once, not once per character.
            let mut faces: Vec<(*const u8, u32, ttf_parser::Face<'_>)> = Vec::new();
            for (ch, glyph) in &selected {
                let (ch, key) = (*ch, (glyph.font.data.as_ptr(), glyph.font.face_index));
                let index = match faces
                    .iter()
                    .position(|(data, index, _)| (*data, *index) == key)
                {
                    Some(index) => index,
                    None => {
                        let face = zpdf_font::parse_ttf_face_safe(&glyph.font.data, key.1)
                            .map_err(|error| invalid(format!("invalid selected font: {error}")))?;
                        faces.push((key.0, key.1, face));
                        faces.len() - 1
                    }
                };
                let face = &faces[index].2;
                let width = face
                    .glyph_hor_advance(ttf_parser::GlyphId(glyph.glyph_id))
                    .map(|width| {
                        (width as f64 * 1000.0 / face.units_per_em() as f64)
                            .round()
                            .max(0.0) as u16
                    })
                    .unwrap_or(1000);
                let position = pen;
                pen += width as f64 / 1000.0 * size;
                if !pen.is_finite() {
                    return Err(invalid("text position overflow"));
                }
                let handle = if let Some((_, _, handle)) =
                    self.provider_faces.iter().find(|(bytes, index, _)| {
                        *index == glyph.font.face_index
                            && (std::sync::Arc::ptr_eq(bytes, &glyph.font.data)
                                || bytes.as_ref() == glyph.font.data.as_ref())
                    }) {
                    *handle
                } else {
                    let handle =
                        self.embed_composite_font_face(&glyph.font.data, glyph.font.face_index)?;
                    self.provider_faces.push((
                        std::sync::Arc::clone(&glyph.font.data),
                        glyph.font.face_index,
                        handle,
                    ));
                    handle
                };
                if let Some((_, text, _)) = runs.last_mut().filter(|(font, _, _)| *font == handle) {
                    text.push(ch);
                } else {
                    runs.push((handle, ch.to_string(), position));
                }
            }
            Ok(runs)
        })();
        let runs = match result {
            Ok(runs) => runs,
            Err(error) => {
                self.embedded_fonts.truncate(start_fonts);
                self.provider_faces.truncate(start_faces);
                return Err(error);
            }
        };
        for (font, text, x) in runs {
            self.add_text_embedded(page, &text, x, y, font, size, color)?;
        }
        Ok(())
    }

    /// Write horizontal multilingual text with Unicode BiDi reordering
    /// (`unicode-bidi`), provider-based per-character font selection, OpenType
    /// shaping (`rustybuzz`: kerning, ligatures, mark positioning, and complex
    /// script shaping for Arabic, Hebrew, Indic, and Thai), and cluster-level
    /// `/ToUnicode` mappings. Clusters that share a code with another source
    /// use `/ActualText` to preserve the original text.
    ///
    /// Returns the total horizontal advance width in PDF points. Existing page
    /// content and embedded fonts are left unmodified if any character has no
    /// registered font or if layout overflows.
    #[allow(clippy::too_many_arguments)]
    pub fn add_shaped_text_with_fonts(
        &mut self,
        page: PageHandle,
        text: &str,
        x: f64,
        y: f64,
        provider: &FontProvider,
        hints: SubstituteHints,
        size: f64,
        color: (f64, f64, f64),
        options: ShapedTextOptions,
    ) -> Result<f64> {
        if page.0 as usize >= self.pages.len()
            || ![x, y, size, color.0, color.1, color.2]
                .into_iter()
                .all(f64::is_finite)
            || size <= 0.0
        {
            return Err(invalid("invalid page, position, color or font size"));
        }
        if text.is_empty() {
            return Ok(0.0);
        }

        let base_level = match options.direction {
            TextDirection::Auto => None,
            TextDirection::Ltr => Some(unicode_bidi::Level::ltr()),
            TextDirection::Rtl => Some(unicode_bidi::Level::rtl()),
        };
        let bidi = unicode_bidi::BidiInfo::new(text, base_level);

        struct VisualFontRun<'a> {
            font_data: std::sync::Arc<[u8]>,
            face_index: u32,
            directional_text: &'a str,
            range: std::ops::Range<usize>,
            script: Script,
            is_rtl: bool,
        }

        let mut visual_font_runs: Vec<VisualFontRun> = Vec::new();
        for para in &bidi.paragraphs {
            let (levels, visual_runs) = bidi.visual_runs(para, para.range.clone());
            for run_range in visual_runs {
                if run_range.is_empty() {
                    continue;
                }
                let is_rtl = levels[run_range.start].is_rtl();
                let run_slice = &text[run_range];

                // Resolve scripts in logical order. Common and Inherited
                // characters follow the previous strong script, or the next
                // one at the start of the directional run.
                let mut script = run_slice
                    .chars()
                    .find_map(strong_script)
                    .unwrap_or(Script::Common);
                let mut sub_runs: Vec<VisualFontRun> = Vec::new();
                let mut chars = run_slice.char_indices().peekable();
                while let Some((offset, ch)) = chars.next() {
                    // Joiners affect shaping and extraction but, like BiDi
                    // controls, do not need their own covering font.
                    if is_bidi_control(ch) || matches!(ch, '\u{200C}' | '\u{200D}') {
                        continue;
                    }
                    if is_variation_selector(ch) {
                        return Err(invalid(format!(
                            "unpaired variation selector U+{:04X}",
                            ch as u32
                        )));
                    }
                    script = strong_script(ch).unwrap_or(script);
                    let vs = chars
                        .peek()
                        .map(|&(_, c)| c)
                        .filter(|&c| is_variation_selector(c));
                    if vs.is_some() {
                        chars.next();
                    }
                    let glyph = provider
                        .resolve_character(
                            FontCharacter {
                                character: ch,
                                variation_selector: vs,
                            },
                            hints,
                        )
                        .or_else(|| {
                            vs.and_then(|_| {
                                provider.resolve_character(
                                    FontCharacter {
                                        character: ch,
                                        variation_selector: None,
                                    },
                                    hints,
                                )
                            })
                        })
                        .ok_or_else(|| {
                            invalid(format!("no registered font covers U+{:04X}", ch as u32))
                        })?;

                    let same_as_last = sub_runs.last().is_some_and(|last| {
                        last.script == script
                            && last.face_index == glyph.font.face_index
                            && (std::sync::Arc::ptr_eq(&last.font_data, &glyph.font.data)
                                || last.font_data.as_ref() == glyph.font.data.as_ref())
                    });
                    if same_as_last {
                        continue;
                    }
                    // Cutting the original slice keeps leading controls and
                    // selectors, and preserves the neighbors across a font
                    // change even when the visual run order is reversed.
                    let start = if let Some(last) = sub_runs.last_mut() {
                        last.range.end = offset;
                        offset
                    } else {
                        0
                    };
                    sub_runs.push(VisualFontRun {
                        font_data: std::sync::Arc::clone(&glyph.font.data),
                        face_index: glyph.font.face_index,
                        directional_text: run_slice,
                        range: start..run_slice.len(),
                        script,
                        is_rtl,
                    });
                }
                // Within an RTL BiDi run, logical sub-runs [A, B] sit visually
                // left-to-right as [B, A].
                if is_rtl {
                    sub_runs.reverse();
                }
                visual_font_runs.extend(sub_runs);
            }
        }

        if visual_font_runs.is_empty() {
            return Ok(0.0);
        }

        type ShapedRuns = Vec<(EmbeddedFontHandle, Vec<ShapedGlyph>)>;
        let start_fonts = self.embedded_fonts.len();
        let start_faces = self.provider_faces.len();
        let shaped_result = (|| -> Result<(ShapedRuns, f64)> {
            let mut pen_x = x;
            let mut pen_y = y;
            let mut embedded_runs: Vec<(EmbeddedFontHandle, Vec<ShapedGlyph>)> = Vec::new();

            for run in &visual_font_runs {
                let ttf_face = zpdf_font::parse_ttf_face_safe(&run.font_data, run.face_index)
                    .map_err(|error| invalid(format!("invalid selected font: {error}")))?;
                let rb_face = rustybuzz::Face::from_slice(&run.font_data, run.face_index)
                    .ok_or_else(|| invalid("cannot create rustybuzz face from font data"))?;
                let upem = f64::from(ttf_face.units_per_em());
                if !upem.is_finite() || upem <= 0.0 {
                    return Err(invalid("selected font has invalid units_per_em"));
                }
                let scale = size / upem;
                let to_milli = 1000.0 / upem;

                let mut buffer = rustybuzz::UnicodeBuffer::new();
                let run_text = &run.directional_text[run.range.clone()];
                buffer.push_str(run_text);
                buffer.set_pre_context(&run.directional_text[..run.range.start]);
                buffer.set_post_context(&run.directional_text[run.range.end..]);
                if let Some(script) = rustybuzz::Script::from_iso15924_tag(ttf_parser::Tag(
                    run.script.as_iso15924_tag(),
                )) {
                    buffer.set_script(script);
                }
                buffer.set_flags(rustybuzz::BufferFlags::REMOVE_DEFAULT_IGNORABLES);
                buffer.set_direction(if run.is_rtl {
                    rustybuzz::Direction::RightToLeft
                } else {
                    rustybuzz::Direction::LeftToRight
                });
                let output = rustybuzz::shape(&rb_face, &[], buffer);
                let infos = output.glyph_infos();
                let positions = output.glyph_positions();
                let cluster_texts = extract_cluster_texts(run_text, infos, run.is_rtl);

                let handle = if let Some((_, _, handle)) =
                    self.provider_faces.iter().find(|(bytes, index, _)| {
                        *index == run.face_index
                            && (std::sync::Arc::ptr_eq(bytes, &run.font_data)
                                || bytes.as_ref() == run.font_data.as_ref())
                    }) {
                    *handle
                } else {
                    let handle = self.embed_composite_font_face(&run.font_data, run.face_index)?;
                    self.provider_faces.push((
                        std::sync::Arc::clone(&run.font_data),
                        run.face_index,
                        handle,
                    ));
                    handle
                };

                let mut glyphs = Vec::with_capacity(infos.len());
                for ((info, pos), unicode) in infos.iter().zip(positions.iter()).zip(cluster_texts)
                {
                    let gid = u16::try_from(info.glyph_id)
                        .map_err(|_| invalid("shaped glyph ID exceeds 16-bit PDF CID range"))?;
                    let gx = pen_x + f64::from(pos.x_offset) * scale;
                    let gy = pen_y + f64::from(pos.y_offset) * scale;
                    pen_x += f64::from(pos.x_advance) * scale;
                    pen_y += f64::from(pos.y_advance) * scale;
                    if !(gx.is_finite() && gy.is_finite() && pen_x.is_finite() && pen_y.is_finite())
                    {
                        return Err(invalid("shaped text position overflow"));
                    }
                    let hmtx_width_milli = ttf_face
                        .glyph_hor_advance(ttf_parser::GlyphId(gid))
                        .map(|w| (f64::from(w) * to_milli).round().max(0.0) as u16)
                        .unwrap_or(1000);
                    glyphs.push(ShapedGlyph {
                        gid,
                        x: gx,
                        y: gy,
                        hmtx_width_milli,
                        unicode,
                    });
                }

                if !glyphs.is_empty() {
                    if let Some((_, existing)) =
                        embedded_runs.last_mut().filter(|(h, _)| *h == handle)
                    {
                        existing.extend(glyphs);
                    } else {
                        embedded_runs.push((handle, glyphs));
                    }
                }
            }

            // Finite endpoints can still have an unrepresentable distance.
            let advance = pen_x - x;
            if !advance.is_finite() {
                return Err(invalid("shaped text advance overflow"));
            }
            Ok((embedded_runs, advance))
        })();

        let (embedded_runs, total_advance) = match shaped_result {
            Ok(result) => result,
            Err(error) => {
                self.embedded_fonts.truncate(start_fonts);
                self.provider_faces.truncate(start_faces);
                return Err(error);
            }
        };

        for (font, glyphs) in embedded_runs {
            self.push_shaped_text_run(page, font, glyphs, size, color)?;
        }
        Ok(total_advance)
    }
}

/// Extract per-glyph source Unicode cluster strings from `rustybuzz` glyph
/// infos. For multi-glyph clusters, only the first glyph receives the cluster's
/// Unicode text so `/ToUnicode` does not duplicate characters.
fn extract_cluster_texts(text: &str, infos: &[rustybuzz::GlyphInfo], is_rtl: bool) -> Vec<String> {
    let mut out = vec![String::new(); infos.len()];
    if infos.is_empty() {
        return out;
    }
    if !is_rtl {
        for i in 0..infos.len() {
            let start = infos[i].cluster as usize;
            if i > 0 && infos[i - 1].cluster as usize == start {
                continue;
            }
            let end = infos[i + 1..]
                .iter()
                .map(|g| g.cluster as usize)
                .find(|&c| c > start)
                .unwrap_or(text.len());
            if let Some(slice) = text.get(start..end) {
                out[i] = slice.chars().filter(|&c| !is_bidi_control(c)).collect();
            }
        }
    } else {
        let mut prev_end = text.len();
        for i in 0..infos.len() {
            let start = infos[i].cluster as usize;
            if i > 0 && infos[i - 1].cluster as usize == start {
                continue;
            }
            let end = prev_end.max(start).min(text.len());
            if let Some(slice) = text.get(start..end) {
                out[i] = slice.chars().filter(|&c| !is_bidi_control(c)).collect();
            }
            prev_end = start;
        }
    }
    out
}

fn standalone_face(bytes: &[u8], face_index: u32) -> Result<Vec<u8>> {
    let face = zpdf_font::parse_ttf_face_safe(bytes, face_index)
        .map_err(|error| invalid(format!("invalid font face: {error}")))?;
    if !bytes.starts_with(b"ttcf") {
        return Ok(bytes.to_vec());
    }
    let raw = face.raw_face();
    if raw.table_records.is_empty() || raw.table_records.len() > 4095 {
        return Err(invalid("invalid TTC table count"));
    }
    // Validate before copying. Overlapping records must not amplify a small
    // input into gigabytes of repeated table payloads.
    let mut total = 0usize;
    let mut tags = std::collections::HashSet::new();
    for record in raw.table_records {
        if !tags.insert(record.tag) {
            return Err(invalid("duplicate TTC table tag"));
        }
        total = total
            .checked_add(record.length as usize)
            .filter(|&size| size <= bytes.len())
            .ok_or_else(|| invalid("TTC table payload exceeds input size"))?;
    }
    let mut tables = Vec::new();
    for record in raw.table_records {
        let tag = record.tag.to_bytes();
        if &tag == b"DSIG" {
            continue;
        }
        let data = raw
            .table(record.tag)
            .ok_or_else(|| invalid("invalid TTC table range"))?;
        let mut data = data.to_vec();
        if &tag == b"head" {
            data.get_mut(8..12)
                .ok_or_else(|| invalid("truncated TTC head"))?
                .fill(0);
        }
        tables.push((tag, data));
    }
    tables.sort_unstable_by_key(|(tag, _)| *tag);
    if tables.is_empty() || tables.len() > 4095 {
        return Err(invalid("invalid TTC table count"));
    }
    let count = tables.len() as u16;
    let power = 1u16 << (15 - count.leading_zeros());
    let mut output = Vec::new();
    output.extend_from_slice(
        if face.tables().cff.is_some() || face.tables().cff2.is_some() {
            b"OTTO"
        } else {
            &[0, 1, 0, 0]
        },
    );
    output.extend_from_slice(&count.to_be_bytes());
    output.extend_from_slice(&(power * 16).to_be_bytes());
    output.extend_from_slice(&(power.trailing_zeros() as u16).to_be_bytes());
    output.extend_from_slice(&(count * 16 - power * 16).to_be_bytes());
    let mut offset = 12usize + tables.len() * 16;
    let mut head = None;
    for (tag, data) in &tables {
        output.extend_from_slice(tag);
        output.extend_from_slice(&checksum(data).to_be_bytes());
        output.extend_from_slice(
            &u32::try_from(offset)
                .map_err(|_| invalid("TTC output too large"))?
                .to_be_bytes(),
        );
        output.extend_from_slice(
            &u32::try_from(data.len())
                .map_err(|_| invalid("TTC table too large"))?
                .to_be_bytes(),
        );
        if tag == b"head" {
            head = Some(offset);
        }
        offset = offset
            .checked_add(data.len())
            .and_then(|value| value.checked_add(3))
            .map(|value| value & !3)
            .ok_or_else(|| invalid("TTC size overflow"))?;
    }
    for (_, data) in tables {
        output.extend_from_slice(&data);
        while output.len() % 4 != 0 {
            output.push(0);
        }
    }
    let head = head.ok_or_else(|| invalid("TTC has no head table"))?;
    let adjustment = 0xB1B0AFBAu32.wrapping_sub(checksum(&output));
    output[head + 8..head + 12].copy_from_slice(&adjustment.to_be_bytes());
    zpdf_font::parse_ttf_face_safe(&output, 0)
        .map_err(|error| invalid(format!("rebuilt TTC face is invalid: {error}")))?;
    Ok(output)
}

fn checksum(bytes: &[u8]) -> u32 {
    bytes.chunks(4).fold(0u32, |sum, chunk| {
        let mut word = [0; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}
