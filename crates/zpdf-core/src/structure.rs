//! Standard PDF structure element roles (ISO 32000-1 §14.8.4).

/// A standard structure type (ISO 32000-1 §14.8.4), the *role* of a structure
/// element after resolving its `/S` through the document's `/RoleMap`. A type
/// outside the standard set (and not mapped onto it) is [`StructRole::Other`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StructRole {
    // Grouping elements (§14.8.4.3).
    Document,
    Part,
    Art,
    Sect,
    Div,
    BlockQuote,
    Caption,
    /// Table of contents (`TOC`).
    Toc,
    /// Table-of-contents item (`TOCI`).
    Toci,
    Index,
    NonStruct,
    Private,
    // Paragraphlike block-level elements (§14.8.4.4).
    P,
    H,
    H1,
    H2,
    H3,
    H4,
    H5,
    H6,
    // List elements.
    L,
    /// List item (`LI`).
    Li,
    /// List-item label (`Lbl`).
    Lbl,
    /// List-item body (`LBody`).
    LBody,
    // Table elements.
    Table,
    /// Table row (`TR`).
    Tr,
    /// Table header cell (`TH`).
    Th,
    /// Table data cell (`TD`).
    Td,
    /// Table header row group (`THead`).
    THead,
    /// Table body row group (`TBody`).
    TBody,
    /// Table footer row group (`TFoot`).
    TFoot,
    // Inline-level elements (§14.8.4.5).
    Span,
    Quote,
    Note,
    Reference,
    BibEntry,
    Code,
    Link,
    Annot,
    // Ruby / Warichu sub-elements.
    Ruby,
    /// Ruby base text (`RB`).
    Rb,
    /// Ruby annotation text (`RT`).
    Rt,
    /// Ruby punctuation (`RP`).
    Rp,
    Warichu,
    /// Warichu text (`WT`).
    Wt,
    /// Warichu punctuation (`WP`).
    Wp,
    // Illustration elements (§14.8.4.6).
    Figure,
    Formula,
    Form,
    /// A non-standard type: the resolved type name (possibly the producer's own,
    /// when `/RoleMap` did not map it onto a standard type).
    Other(String),
}

impl StructRole {
    /// Classify a (role-map-resolved) structure-type *name* into a standard role,
    /// or [`StructRole::Other`] when it is not one of the standard types.
    pub fn from_name(name: &str) -> Self {
        use StructRole::*;
        match name {
            "Document" => Document,
            "Part" => Part,
            "Art" => Art,
            "Sect" => Sect,
            "Div" => Div,
            "BlockQuote" => BlockQuote,
            "Caption" => Caption,
            "TOC" => Toc,
            "TOCI" => Toci,
            "Index" => Index,
            "NonStruct" => NonStruct,
            "Private" => Private,
            "P" => P,
            "H" => H,
            "H1" => H1,
            "H2" => H2,
            "H3" => H3,
            "H4" => H4,
            "H5" => H5,
            "H6" => H6,
            "L" => L,
            "LI" => Li,
            "Lbl" => Lbl,
            "LBody" => LBody,
            "Table" => Table,
            "TR" => Tr,
            "TH" => Th,
            "TD" => Td,
            "THead" => THead,
            "TBody" => TBody,
            "TFoot" => TFoot,
            "Span" => Span,
            "Quote" => Quote,
            "Note" => Note,
            "Reference" => Reference,
            "BibEntry" => BibEntry,
            "Code" => Code,
            "Link" => Link,
            "Annot" => Annot,
            "Ruby" => Ruby,
            "RB" => Rb,
            "RT" => Rt,
            "RP" => Rp,
            "Warichu" => Warichu,
            "WT" => Wt,
            "WP" => Wp,
            "Figure" => Figure,
            "Formula" => Formula,
            "Form" => Form,
            other => Other(other.to_string()),
        }
    }

    /// The canonical PDF type name for this role (`Toc` → `"TOC"`, `Li` → `"LI"`,
    /// …). For [`StructRole::Other`] this is the resolved producer type name.
    pub fn as_str(&self) -> &str {
        use StructRole::*;
        match self {
            Document => "Document",
            Part => "Part",
            Art => "Art",
            Sect => "Sect",
            Div => "Div",
            BlockQuote => "BlockQuote",
            Caption => "Caption",
            Toc => "TOC",
            Toci => "TOCI",
            Index => "Index",
            NonStruct => "NonStruct",
            Private => "Private",
            P => "P",
            H => "H",
            H1 => "H1",
            H2 => "H2",
            H3 => "H3",
            H4 => "H4",
            H5 => "H5",
            H6 => "H6",
            L => "L",
            Li => "LI",
            Lbl => "Lbl",
            LBody => "LBody",
            Table => "Table",
            Tr => "TR",
            Th => "TH",
            Td => "TD",
            THead => "THead",
            TBody => "TBody",
            TFoot => "TFoot",
            Span => "Span",
            Quote => "Quote",
            Note => "Note",
            Reference => "Reference",
            BibEntry => "BibEntry",
            Code => "Code",
            Link => "Link",
            Annot => "Annot",
            Ruby => "Ruby",
            Rb => "RB",
            Rt => "RT",
            Rp => "RP",
            Warichu => "Warichu",
            Wt => "WT",
            Wp => "WP",
            Figure => "Figure",
            Formula => "Formula",
            Form => "Form",
            Other(s) => s,
        }
    }

    /// True when this is a recognized standard structure type (not
    /// [`StructRole::Other`]).
    pub fn is_standard(&self) -> bool {
        !matches!(self, StructRole::Other(_))
    }

    /// True for a heading role (`H` or `H1`…`H6`).
    pub fn is_heading(&self) -> bool {
        use StructRole::*;
        matches!(self, H | H1 | H2 | H3 | H4 | H5 | H6)
    }

    /// True for a block-level role — a grouping element or a block-level
    /// structure element (paragraph, heading, list item, table row, figure …)
    /// that begins on its own line when serializing the tree to reading-ordered
    /// text. Inline-level roles (`Span`, `Quote`, `Link`, `Reference`,
    /// ruby/warichu …), the transparent `NonStruct`/`Private` grouping, and the
    /// *intra-line* structure roles flow inline: a list item's label and body
    /// (`Lbl`/`LBody`) read on one line with the item, and a row's cells
    /// (`TH`/`TD`, and the `THead`/`TBody`/`TFoot` row groups) read across the
    /// row rather than each on its own line.
    pub fn is_block_level(&self) -> bool {
        use StructRole::*;
        matches!(
            self,
            Document
                | Part
                | Art
                | Sect
                | Div
                | BlockQuote
                | Caption
                | Toc
                | Toci
                | Index
                | P
                | H
                | H1
                | H2
                | H3
                | H4
                | H5
                | H6
                | L
                | Li
                | Table
                | Tr
                // `Note`: spec-inline (§14.8.4.5), but a footnote/endnote reads
                // as its own block in logical order, like mainstream extractors.
                | Note
                | Figure
                | Formula
        )
    }
}
