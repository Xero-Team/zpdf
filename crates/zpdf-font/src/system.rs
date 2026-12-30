//! System-font discovery for non-embedded PDF fonts.
//!
//! Non-embedded fonts (`/FontFile*` absent) otherwise render no glyphs: the
//! PDF carries only metrics. This module finds an installed substitute by
//! scanning the platform font directories once, indexing every face by
//! PostScript name, full name, and family + style, and resolving `/BaseFont`
//! names against that index: exact PostScript match first ("ArialMT",
//! "Arial-BoldMT"), then suffix-stripped family + style
//! ("TimesNewRomanPS-BoldMT" → "timesnewroman" + bold), then aliases
//! (Helvetica → Arial), then CJK defaults by CID ordering, and finally a
//! generic serif/sans/mono face.
//!
//! Scanning reads only each file's sfnt directory and `name` table via
//! partial reads (TTC collections enumerate every face); full file bytes are
//! loaded — and cached per path — only when a face is actually substituted.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

const MAX_SYSTEM_FONT_BYTES: u64 = 256 * 1024 * 1024;

/// A face matched in the system-font index, ready to hand to
/// [`LoadedFont::new_substitute`](crate::LoadedFont::new_substitute).
#[derive(Debug, Clone)]
pub struct SystemFontMatch {
    /// Whole font-file bytes (shared; TTC collections are loaded once).
    pub data: Arc<[u8]>,
    /// Face index inside the file (0 for plain TTF/OTF).
    pub face_index: u32,
}

/// FontDescriptor-derived hints that guide substitution when the name alone
/// doesn't resolve.
#[derive(Debug, Clone, Copy, Default)]
pub struct SubstituteHints {
    pub bold: bool,
    pub italic: bool,
    pub serif: bool,
    pub fixed_pitch: bool,
}

/// Find a system font for a PDF `/BaseFont` name (subset prefixes are
/// stripped). `ordering` is the CID ordering ("GB1", "CNS1", "Japan1",
/// "Korea1") of a composite font, used to pick a CJK default when the name
/// itself doesn't match anything installed.
pub fn find_system_font(
    base_font: &str,
    hints: SubstituteHints,
    ordering: Option<&str>,
) -> Option<SystemFontMatch> {
    let index = font_index();
    if index.faces.is_empty() {
        return None;
    }

    for key in font_candidates(base_font, hints, ordering) {
        if let Some((path, face_index)) = index.faces.get(key.as_str()) {
            if let Some(data) = load_font_bytes(path) {
                tracing::debug!(
                    "substituting system font {} (face {face_index}) for {base_font}",
                    path.display()
                );
                return Some(SystemFontMatch {
                    data,
                    face_index: *face_index,
                });
            }
        }
    }
    tracing::debug!("no system font found for {base_font}");
    None
}

/// Preserve one matching order for installed and explicitly registered fonts.
pub(crate) fn font_candidates(
    base_font: &str,
    hints: SubstituteHints,
    ordering: Option<&str>,
) -> Vec<String> {
    font_candidates_with(base_font, hints, ordering, normalize)
}

/// [`font_candidates`] with the caller's key normalization, so lookups use the
/// same keys as the index they search: the installed-font index is ASCII-only,
/// while application-registered names keep non-ASCII letters.
pub(crate) fn font_candidates_with(
    base_font: &str,
    hints: SubstituteHints,
    ordering: Option<&str>,
    normalize: fn(&str) -> String,
) -> Vec<String> {
    let name = strip_subset_prefix(base_font);
    let (family_part, style_part) = split_family_style(name);
    let lower = name.to_ascii_lowercase();
    let bold =
        hints.bold || style_part.to_ascii_lowercase().contains("bold") || lower.contains("bold");
    let italic = hints.italic
        || {
            let sp = style_part.to_ascii_lowercase();
            sp.contains("italic") || sp.contains("oblique")
        }
        || lower.contains("italic")
        || lower.contains("oblique");
    let style = style_suffix(bold, italic);

    let full_norm = normalize(name);
    let family_norm = strip_ps_suffixes(&normalize(family_part));

    // Candidate keys, most to least specific. Each styled key also retries
    // without the style suffix — a regular face beats no face.
    let mut candidates: Vec<String> = Vec::new();
    let push = |candidates: &mut Vec<String>, base: &str| {
        if base.is_empty() {
            return;
        }
        if !style.is_empty() {
            candidates.push(format!("{base}{style}"));
        }
        candidates.push(base.to_string());
    };

    // CJK defaults come from the descriptor's CID ordering, or — for Source Han
    // / Noto CJK / Adobe CJK fonts that declare Adobe-Identity and so carry no
    // ordering — are inferred from the family name.
    let cjk_order = if ordering_defaults(ordering).is_empty() {
        cjk_ordering_for(base_font)
    } else {
        ordering
    };

    // The PS name itself (no style suffix games — it already encodes style).
    candidates.push(full_norm.clone());
    push(&mut candidates, &strip_ps_suffixes(&full_norm));
    push(&mut candidates, &family_norm);
    if let Some(alias) = alias_for(&family_norm) {
        push(&mut candidates, alias);
    }
    for fam in ordering_defaults(cjk_order) {
        push(&mut candidates, fam);
    }
    for fam in generic_defaults(hints) {
        push(&mut candidates, fam);
    }

    candidates
}

/// Strip a `ABCDEF+` subset prefix.
pub(crate) fn strip_subset_prefix(name: &str) -> &str {
    match name.split_once('+') {
        Some((prefix, rest))
            if prefix.len() == 6 && prefix.bytes().all(|b| b.is_ascii_uppercase()) =>
        {
            rest
        }
        _ => name,
    }
}

/// Split "Family-StyleTokens" / "Family,StyleTokens" at the first separator.
fn split_family_style(name: &str) -> (&str, &str) {
    match name.split_once(['-', ',']) {
        Some((fam, style)) => (fam, style),
        None => (name, ""),
    }
}

/// Lowercase alphanumerics only: "Times New Roman PS-MT" → "timesnewromanpsmt".
pub(crate) fn normalize(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Strip the PostScript-name suffixes Adobe/Monotype tack onto Windows core
/// fonts: "timesnewromanpsmt" → "timesnewroman", "arialmt" → "arial".
fn strip_ps_suffixes(norm: &str) -> String {
    let mut s = norm;
    loop {
        let before = s;
        for suffix in ["psmt", "ps", "mt"] {
            if let Some(stripped) = s.strip_suffix(suffix) {
                if !stripped.is_empty() {
                    s = stripped;
                }
            }
        }
        if s == before {
            return s.to_string();
        }
    }
}

pub(crate) fn style_suffix(bold: bool, italic: bool) -> &'static str {
    match (bold, italic) {
        (true, true) => "#bi",
        (true, false) => "#b",
        (false, true) => "#i",
        (false, false) => "",
    }
}

/// Well-known PDF base fonts → installed family (normalized).
fn alias_for(family_norm: &str) -> Option<&'static str> {
    Some(match family_norm {
        "helvetica" | "helveticaneue" | "arialmt" => "arial",
        "times" | "timesroman" | "timesnewromanps" => "timesnewroman",
        "courier" | "couriernewps" => "couriernew",
        "zadb" => "zapfdingbats",
        // Common CJK PostScript families → Windows faces.
        "stsong" | "stsongstd" | "songti" | "songtisc" => "simsun",
        "stheiti" | "heiti" | "heitisc" => "simhei",
        "stkaiti" | "kaiti" | "kaitisc" => "kaiti",
        "stfangsong" | "fangsong" => "fangsong",
        "msmincho" | "hiraminprow3" | "hiraginominchopro" => "msmincho",
        "msgothic" | "hirakakuprow3" | "hiraginokakugothicpro" => "msgothic",
        "mingti" | "mingliu" => "mingliu",
        "batangche" => "batang",
        _ => return None,
    })
}

/// Infer a CJK CID ordering ("GB1"/"CNS1"/"Japan1"/"Korea1") from a well-known
/// pan-CJK or Adobe CJK font name. Source Han / Noto CJK fonts declare an
/// Adobe-Identity ordering, so [`ordering_defaults`] alone yields nothing for
/// them; this recovers a sensible CJK default from the region-tagged name.
/// Returns `None` for non-CJK names (so callers don't substitute a CJK face
/// for a Latin font).
pub fn cjk_ordering_for(base_font: &str) -> Option<&'static str> {
    let n = normalize(strip_subset_prefix(base_font));
    let is_han = n.contains("sourcehan")
        || n.contains("notosanscjk")
        || n.contains("notoserifcjk")
        || n.contains("notocjk");
    if is_han {
        // Region tag follows "sans"/"serif"/"cjk": ...tc/hk → Traditional,
        // ...jp/ja → Japanese, ...kr → Korean, ...sc/cn or untagged → Simplified.
        if n.contains("tc") || n.contains("hk") {
            return Some("CNS1");
        }
        if n.contains("jp") || n.contains("ja") {
            return Some("Japan1");
        }
        if n.contains("kr") || n.contains("ko") {
            return Some("Korea1");
        }
        return Some("GB1");
    }
    // Adobe CJK collection fonts (also commonly non-embedded / Identity).
    if n.contains("adobeming") || n.contains("adobefanheiti") {
        return Some("CNS1");
    }
    if n.contains("kozmin") || n.contains("kozgo") || n.contains("adobegothic") {
        return Some("Japan1");
    }
    if n.contains("adobemyungjo") || n.contains("adobeg0thic") {
        return Some("Korea1");
    }
    if n.contains("adobesong")
        || n.contains("adobeheiti")
        || n.contains("adobefangsong")
        || n.contains("adobekaiti")
    {
        return Some("GB1");
    }
    None
}

/// Return the static canonical CJK CID ordering recognized by system-font
/// fallback, discarding arbitrary or unrecognized PDF `/Ordering` strings.
pub fn canonical_cid_ordering(ordering: &str) -> Option<&'static str> {
    match ordering {
        "GB1" => Some("GB1"),
        "CNS1" => Some("CNS1"),
        "Japan1" => Some("Japan1"),
        "Korea1" => Some("Korea1"),
        "KR" => Some("KR"),
        _ => None,
    }
}

/// Default CJK families for a composite font's CID ordering.
fn ordering_defaults(ordering: Option<&str>) -> &'static [&'static str] {
    match ordering {
        Some("GB1") => &[
            "microsoftyahei",
            "simsun",
            "simhei",
            "pingfangsc",
            "stheiti",
            "notosanscjksc",
        ],
        Some("CNS1") => &[
            "microsoftjhenghei",
            "mingliu",
            "pmingliu",
            "pingfangtc",
            "notosanscjktc",
        ],
        Some("Japan1") => &[
            "yugothic",
            "msgothic",
            "meiryo",
            "msmincho",
            "hiraginosans",
            "notosanscjkjp",
        ],
        Some("Korea1" | "KR") => &[
            "malgungothic",
            "batang",
            "gulim",
            "applesdgothicneo",
            "notosanscjkkr",
        ],
        _ => &[],
    }
}

/// Last-resort families by descriptor hints.
fn generic_defaults(hints: SubstituteHints) -> &'static [&'static str] {
    if hints.fixed_pitch {
        &[
            "couriernew",
            "consolas",
            "menlo",
            "courier",
            "dejavusansmono",
            "liberationmono",
        ]
    } else if hints.serif {
        &[
            "timesnewroman",
            "georgia",
            "times",
            "dejavuserif",
            "liberationserif",
            "notoserif",
        ]
    } else {
        &[
            "arial",
            "segoeui",
            "helvetica",
            "helveticaneue",
            "dejavusans",
            "liberationsans",
            "notosans",
        ]
    }
}

// ---------------------------------------------------------------------------
// Index construction
// ---------------------------------------------------------------------------

struct FontIndex {
    /// normalized key → (file, face index). Keys: PS name, full name,
    /// family(+`#b`/`#i`/`#bi` style suffix), and the file stem.
    faces: HashMap<String, (PathBuf, u32)>,
}

fn font_index() -> &'static FontIndex {
    static INDEX: OnceLock<FontIndex> = OnceLock::new();
    INDEX.get_or_init(build_font_index)
}

/// Per-path cache of loaded font files, so a TTC shared by several live PDF
/// fonts is read once. Weak entries avoid retaining every substituted font for
/// the remainder of the process after its document/page has been dropped.
fn load_font_bytes(path: &Path) -> Option<Arc<[u8]>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Weak<[u8]>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(data) = cache.lock().ok()?.get(path).and_then(Weak::upgrade) {
        return Some(data);
    }
    if fs::metadata(path).ok()?.len() > MAX_SYSTEM_FONT_BYTES {
        tracing::warn!("system font {} exceeds the size limit", path.display());
        return None;
    }
    let data: Arc<[u8]> = Arc::from(fs::read(path).ok()?);
    // Another thread may have populated the entry while this file was read.
    let mut cache = cache.lock().ok()?;
    if let Some(existing) = cache.get(path).and_then(Weak::upgrade) {
        return Some(existing);
    }
    cache.insert(path.to_path_buf(), Arc::downgrade(&data));
    Some(data)
}

fn build_font_index() -> FontIndex {
    let mut faces = HashMap::new();
    let mut visited = HashSet::new();
    for dir in font_dirs() {
        scan_dir(&dir, 0, &mut visited, &mut faces);
    }
    tracing::debug!("system font index: {} keys", faces.len());
    FontIndex { faces }
}

#[cfg(any(
    test,
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "visionos"
))]
fn apple_mobile_font_dirs(home: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/System/Library/Fonts/Core"),
        PathBuf::from("/System/Library/Fonts/CoreAddition"),
        PathBuf::from("/System/Library/Fonts/CoreUI"),
        PathBuf::from("/System/Library/Fonts/AppFonts"),
        PathBuf::from("/System/Library/Fonts/Supplemental"),
        PathBuf::from("/System/Library/Fonts/Cache"),
        PathBuf::from("/System/Library/Fonts"),
        PathBuf::from("/Library/Fonts"),
    ];
    if let Some(home) = home {
        dirs.push(PathBuf::from(home).join("Library/Fonts"));
    }
    dirs
}

fn font_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    // Explicit override/extension (useful for tests and headless systems).
    if let Some(extra) = std::env::var_os("ZPDF_FONT_DIRS") {
        dirs.extend(std::env::split_paths(&extra));
    }

    #[cfg(target_os = "windows")]
    {
        let windir = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        dirs.push(windir.join("Fonts"));
        if let Some(lad) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(lad).join(r"Microsoft\Windows\Fonts"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        dirs.push(PathBuf::from("/System/Library/Fonts"));
        dirs.push(PathBuf::from("/System/Library/Fonts/Supplemental"));
        dirs.push(PathBuf::from("/Library/Fonts"));
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(PathBuf::from(home).join("Library/Fonts"));
        }
    }
    #[cfg(any(
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "visionos"
    ))]
    {
        let home = std::env::var_os("HOME");
        dirs.extend(apple_mobile_font_dirs(home.as_deref()));
    }
    #[cfg(all(
        unix,
        not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "tvos",
            target_os = "watchos",
            target_os = "visionos"
        ))
    ))]
    {
        dirs.push(PathBuf::from("/usr/share/fonts"));
        dirs.push(PathBuf::from("/usr/local/share/fonts"));
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            dirs.push(home.join(".fonts"));
            dirs.push(home.join(".local/share/fonts"));
        }
    }

    dirs
}

fn scan_dir(
    dir: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    faces: &mut HashMap<String, (PathBuf, u32)>,
) {
    scan_dir_with(dir, depth, visited, &mut |path| scan_font_file(path, faces));
}

fn scan_dir_with(
    dir: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    on_font: &mut impl FnMut(&Path),
) {
    if depth > 4 {
        return;
    }
    let key = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(key) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_dir_with(&path, depth + 1, visited, on_font);
            continue;
        }
        let is_font = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "ttf" | "otf" | "ttc" | "otc"
            )
        });
        if is_font {
            on_font(&path);
        }
    }
}

fn scan_font_file(path: &Path, faces: &mut HashMap<String, (PathBuf, u32)>) {
    let Ok(mut file) = fs::File::open(path) else {
        return;
    };
    let mut tag = [0u8; 4];
    if file.read_exact(&mut tag).is_err() {
        return;
    }

    let face_offsets: Vec<(u32, u64)> = if &tag == b"ttcf" {
        // TTC header: tag, version, numFonts, then numFonts × u32 offsets.
        let mut header = [0u8; 8];
        if file.read_exact(&mut header).is_err() {
            return;
        }
        let num_fonts = u32::from_be_bytes([header[4], header[5], header[6], header[7]]).min(64);
        let mut offsets = Vec::with_capacity(num_fonts as usize);
        let mut buf = [0u8; 4];
        for i in 0..num_fonts {
            if file.read_exact(&mut buf).is_err() {
                return;
            }
            offsets.push((i, u32::from_be_bytes(buf) as u64));
        }
        offsets
    } else if matches!(&tag, b"\x00\x01\x00\x00" | b"OTTO" | b"true" | b"typ1") {
        vec![(0, 0)]
    } else {
        return;
    };

    for (face_index, sfnt_offset) in face_offsets {
        if let Some(names) = read_face_names(&mut file, sfnt_offset) {
            insert_face(faces, path, face_index, &names);
        }
    }

    // The file stem is a handy alias ("msyh" → Microsoft YaHei face 0).
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        let key = normalize(stem);
        if !key.is_empty() {
            faces.entry(key).or_insert_with(|| (path.to_path_buf(), 0));
        }
    }
}

struct FaceNames {
    ps_name: Option<String>,
    full_name: Option<String>,
    family: Option<String>,
    subfamily: Option<String>,
    typo_family: Option<String>,
    typo_subfamily: Option<String>,
}

fn insert_face(
    faces: &mut HashMap<String, (PathBuf, u32)>,
    path: &Path,
    face_index: u32,
    names: &FaceNames,
) {
    let mut add = |key: String| {
        if !key.is_empty() {
            // First wins: earlier directories (and earlier faces) take priority.
            faces
                .entry(key)
                .or_insert_with(|| (path.to_path_buf(), face_index));
        }
    };

    if let Some(ps) = &names.ps_name {
        add(normalize(ps));
    }
    if let Some(full) = &names.full_name {
        add(normalize(full));
    }
    for (family, subfamily) in [
        (&names.typo_family, &names.typo_subfamily),
        (&names.family, &names.subfamily),
    ] {
        if let Some(fam) = family {
            let sub = subfamily.as_deref().unwrap_or("").to_ascii_lowercase();
            let bold = sub.contains("bold");
            let italic = sub.contains("italic") || sub.contains("oblique");
            add(format!("{}{}", normalize(fam), style_suffix(bold, italic)));
        }
    }
}

/// Read the `name` table of the face whose sfnt directory starts at
/// `sfnt_offset`, with bounded partial reads only.
fn read_face_names(file: &mut fs::File, sfnt_offset: u64) -> Option<FaceNames> {
    let mut header = [0u8; 12];
    file.seek(SeekFrom::Start(sfnt_offset)).ok()?;
    file.read_exact(&mut header).ok()?;
    let num_tables = u16::from_be_bytes([header[4], header[5]]).min(512) as usize;

    let mut directory = vec![0u8; num_tables * 16];
    file.read_exact(&mut directory).ok()?;

    let mut name_table: Option<(u64, usize)> = None;
    for rec in directory.as_chunks::<16>().0 {
        if &rec[0..4] == b"name" {
            let offset = u32::from_be_bytes([rec[8], rec[9], rec[10], rec[11]]) as u64;
            let length = u32::from_be_bytes([rec[12], rec[13], rec[14], rec[15]]) as usize;
            // Table offsets are absolute file offsets, also for TTC faces.
            name_table = Some((offset, length.min(1 << 20)));
            break;
        }
    }
    let (offset, length) = name_table?;
    if length < 6 {
        return None;
    }
    let mut table = vec![0u8; length];
    file.seek(SeekFrom::Start(offset)).ok()?;
    file.read_exact(&mut table).ok()?;

    Some(parse_name_table(&table))
}

fn parse_name_table(table: &[u8]) -> FaceNames {
    let mut names = FaceNames {
        ps_name: None,
        full_name: None,
        family: None,
        subfamily: None,
        typo_family: None,
        typo_subfamily: None,
    };
    if table.len() < 6 {
        return names;
    }
    let count = u16::from_be_bytes([table[2], table[3]]) as usize;
    let string_offset = u16::from_be_bytes([table[4], table[5]]) as usize;

    // (slot, current priority); higher priority wins.
    let mut best: HashMap<u16, u8> = HashMap::new();

    for i in 0..count {
        let rec = 6 + i * 12;
        if rec + 12 > table.len() {
            break;
        }
        let platform = u16::from_be_bytes([table[rec], table[rec + 1]]);
        let encoding = u16::from_be_bytes([table[rec + 2], table[rec + 3]]);
        let language = u16::from_be_bytes([table[rec + 4], table[rec + 5]]);
        let name_id = u16::from_be_bytes([table[rec + 6], table[rec + 7]]);
        let len = u16::from_be_bytes([table[rec + 8], table[rec + 9]]) as usize;
        let off = u16::from_be_bytes([table[rec + 10], table[rec + 11]]) as usize;

        if !matches!(name_id, 1 | 2 | 4 | 6 | 16 | 17) {
            continue;
        }

        // Prefer Windows en-US Unicode, then any Windows Unicode, then
        // Unicode-platform, then Mac Roman.
        let priority = match (platform, encoding) {
            (3, 1) | (3, 10) if language == 0x409 => 4,
            (3, 1) | (3, 10) => 3,
            (0, _) => 2,
            (1, 0) => 1,
            _ => continue,
        };
        if best.get(&name_id).copied().unwrap_or(0) >= priority {
            continue;
        }

        let start = string_offset + off;
        let Some(bytes) = table.get(start..start + len) else {
            continue;
        };
        let value = if platform == 1 {
            // Mac Roman ≈ ASCII for the names we care about.
            bytes.iter().map(|&b| b as char).collect::<String>()
        } else {
            // UTF-16BE.
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        };
        let value = value.trim().to_string();
        if value.is_empty() {
            continue;
        }
        best.insert(name_id, priority);
        match name_id {
            1 => names.family = Some(value),
            2 => names.subfamily = Some(value),
            4 => names.full_name = Some(value),
            6 => names.ps_name = Some(value),
            16 => names.typo_family = Some(value),
            17 => names.typo_subfamily = Some(value),
            _ => {}
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subset_prefix_stripping() {
        assert_eq!(strip_subset_prefix("ABCDEF+ArialMT"), "ArialMT");
        assert_eq!(strip_subset_prefix("ArialMT"), "ArialMT");
        // Lowercase / short prefixes are not subset tags.
        assert_eq!(strip_subset_prefix("Abc+Foo"), "Abc+Foo");
        assert_eq!(strip_subset_prefix("AB+Foo"), "AB+Foo");
    }

    #[test]
    fn name_normalization() {
        assert_eq!(normalize("Times New Roman PS-MT"), "timesnewromanpsmt");
        assert_eq!(strip_ps_suffixes("timesnewromanpsmt"), "timesnewroman");
        assert_eq!(strip_ps_suffixes("arialmt"), "arial");
        assert_eq!(
            strip_ps_suffixes("courierneWps".to_ascii_lowercase().as_str()),
            "couriernew"
        );
    }

    #[test]
    fn family_style_splitting() {
        assert_eq!(split_family_style("Arial-BoldMT"), ("Arial", "BoldMT"));
        assert_eq!(
            split_family_style("Frutiger,Italic"),
            ("Frutiger", "Italic")
        );
        assert_eq!(split_family_style("Verdana"), ("Verdana", ""));
    }

    #[test]
    fn alias_resolution() {
        assert_eq!(alias_for("helvetica"), Some("arial"));
        assert_eq!(alias_for("times"), Some("timesnewroman"));
        assert_eq!(alias_for("courier"), Some("couriernew"));
        assert_eq!(alias_for("verdana"), None);
    }

    #[test]
    fn cjk_ordering_inference() {
        // Source Han / Noto CJK carry Adobe-Identity, so the region-tagged name
        // is the only ordering signal.
        assert_eq!(
            cjk_ordering_for("DISOTQ+SourceHanSansSC-Light"),
            Some("GB1")
        );
        assert_eq!(cjk_ordering_for("SourceHanSerifTC"), Some("CNS1"));
        assert_eq!(cjk_ordering_for("NotoSansCJKjp-Regular"), Some("Japan1"));
        assert_eq!(cjk_ordering_for("NotoSansCJKkr"), Some("Korea1"));
        // Untagged pan-CJK defaults to Simplified.
        assert_eq!(cjk_ordering_for("SourceHanSans"), Some("GB1"));
        // Non-CJK names must not be misrouted to a CJK face.
        assert_eq!(cjk_ordering_for("ArialMT"), None);
        assert_eq!(cjk_ordering_for("TimesNewRomanPS-BoldMT"), None);
    }

    #[test]
    fn name_table_parsing_prefers_windows_unicode() {
        // Two records for nameID 6: Mac Roman "MacName", Windows en-US "WinName".
        let mac = b"MacName";
        let win: Vec<u8> = "WinName"
            .encode_utf16()
            .flat_map(|u| u.to_be_bytes())
            .collect();
        let mut table = Vec::new();
        table.extend_from_slice(&0u16.to_be_bytes()); // format
        table.extend_from_slice(&2u16.to_be_bytes()); // count
        let string_offset = 6 + 2 * 12;
        table.extend_from_slice(&(string_offset as u16).to_be_bytes());
        // record 1: Mac Roman (1,0), lang 0, nameID 6
        for v in [1u16, 0, 0, 6, mac.len() as u16, 0] {
            table.extend_from_slice(&v.to_be_bytes());
        }
        // record 2: Windows (3,1), lang 0x409, nameID 6
        for v in [3u16, 1, 0x409, 6, win.len() as u16, mac.len() as u16] {
            table.extend_from_slice(&v.to_be_bytes());
        }
        table.extend_from_slice(mac);
        table.extend_from_slice(&win);

        let names = parse_name_table(&table);
        assert_eq!(names.ps_name.as_deref(), Some("WinName"));
    }

    #[test]
    fn apple_mobile_font_dirs_cover_ios_system_paths() {
        let dirs = apple_mobile_font_dirs(Some(std::ffi::OsStr::new("/var/mobile")));
        assert!(dirs.contains(&PathBuf::from("/System/Library/Fonts/Core")));
        assert!(dirs.contains(&PathBuf::from("/System/Library/Fonts/CoreAddition")));
        assert!(dirs.contains(&PathBuf::from("/System/Library/Fonts/CoreUI")));
        assert!(dirs.contains(&PathBuf::from("/System/Library/Fonts")));
        assert!(dirs.contains(&PathBuf::from("/Library/Fonts")));
        assert!(dirs.contains(&PathBuf::from("/var/mobile/Library/Fonts")));
        assert!(!dirs.contains(&PathBuf::from("/usr/share/fonts")));

        let no_home = apple_mobile_font_dirs(None);
        assert_eq!(no_home.len() + 1, dirs.len());
    }

    #[test]
    fn scan_dir_deduplicates_overlapping_roots_preserving_priority() {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let unique = format!(
            "zpdf-system-scan-dedup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let root = std::env::temp_dir().join(unique);
        let _guard = TempDirGuard(root.clone());

        let core = root.join("Core");
        let nested = core.join("Nested");
        let extra = root.join("Extra");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&extra).unwrap();

        let priority_font = core.join("priority.ttf");
        let nested_font = nested.join("nested.otf");
        let extra_font = extra.join("extra.ttc");
        let top_font = root.join("top.ttf");
        for path in [&priority_font, &nested_font, &extra_font, &top_font] {
            fs::write(path, b"").unwrap();
        }

        // Mirror Apple mobile root ordering: priority subdir before its parent.
        let mut visited_dirs = HashSet::new();
        let mut seen_fonts = Vec::new();
        for dir in [&core, &root, &core] {
            scan_dir_with(dir, 0, &mut visited_dirs, &mut |path| {
                seen_fonts.push(fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
            });
        }

        assert_eq!(
            seen_fonts.len(),
            4,
            "every font file should be scanned exactly once: {seen_fonts:?}"
        );
        let unique_fonts: HashSet<_> = seen_fonts.iter().collect();
        assert_eq!(unique_fonts.len(), 4);

        let canon_priority = fs::canonicalize(&priority_font).unwrap();
        let canon_nested = fs::canonicalize(&nested_font).unwrap();
        let canon_top = fs::canonicalize(&top_font).unwrap();
        let canon_extra = fs::canonicalize(&extra_font).unwrap();

        // Priority subdir and its children must be visited before parent/sibling fonts.
        let first_two: HashSet<_> = seen_fonts[..2].iter().collect();
        assert!(first_two.contains(&canon_priority));
        assert!(first_two.contains(&canon_nested));
        let last_two: HashSet<_> = seen_fonts[2..].iter().collect();
        assert!(last_two.contains(&canon_top));
        assert!(last_two.contains(&canon_extra));
    }

    #[test]
    #[cfg(windows)]
    fn windows_index_finds_arial() {
        // Arial ships with every Windows since 3.1; if this fails the scanner
        // is broken, not the machine.
        let m = find_system_font("ArialMT", SubstituteHints::default(), None);
        assert!(m.is_some(), "ArialMT should resolve on Windows");
        let m = find_system_font("Arial-BoldMT", SubstituteHints::default(), None);
        assert!(m.is_some(), "Arial-BoldMT should resolve on Windows");
        let m = find_system_font("Helvetica", SubstituteHints::default(), None);
        assert!(m.is_some(), "Helvetica should alias to Arial on Windows");
    }
}
