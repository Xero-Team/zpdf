use zpdf_font::encoding::{Encoding, SYMBOL_ENCODING};
use zpdf_font::glyph_list::{glyph_name_to_char, glyph_name_to_string};
use zpdf_font::LoadedFont;

#[test]
fn symbol_equations_keep_quantifiers_relations_and_arrows() {
    let mut font = LoadedFont::new_placeholder("Symbol".into());
    font.encoding = Some(Encoding::from_base(&SYMBOL_ENCODING));
    font.symbolic = true;
    assert_eq!(
        font.decode_to_string(b"\x22a\xCEb\xDE\x24g\xCFd"),
        "∀α∈β⇒∃γ∉δ"
    );
}

#[test]
fn every_defined_symbol_code_has_a_unicode_mapping() {
    for (code, name) in SYMBOL_ENCODING.iter().enumerate() {
        let Some(name) = name else { continue };
        let ch = glyph_name_to_char(name)
            .unwrap_or_else(|| panic!("missing Symbol mapping for {code:#04x} /{name}"));
        assert_eq!(glyph_name_to_string(name), Some(ch.to_string()), "{name}");
    }

    // Distinguish variant letters, math symbols and Adobe's private-use pieces.
    for (name, expected) in [
        ("theta1", 'ϑ'),
        ("phi1", 'ϕ'),
        ("omega1", 'ϖ'),
        ("suchthat", '∋'),
        ("arrowboth", '↔'),
        ("arrowdblboth", '⇔'),
        ("integraltp", '⌠'),
        ("integralex", '\u{F8F5}'),
        ("bracerightbt", '\u{F8FE}'),
    ] {
        assert_eq!(glyph_name_to_char(name), Some(expected), "{name}");
    }
}
