use zpdf_font::encoding::Encoding;
use zpdf_font::glyph_list::{
    glyph_name_to_char, glyph_name_to_string, zapf_dingbats_glyph_name_to_char,
    zapf_dingbats_glyph_name_to_string,
};
use zpdf_font::LoadedFont;

#[test]
fn differences_expand_ligatures_and_mixed_unicode_components() {
    let mut encoding = Encoding::win_ansi();
    encoding.apply_difference(b'A', "f_f_i.alt");
    encoding.apply_difference(b'B', "A_uni0301");
    encoding.apply_difference(b'C', "uni0042_u1F600");
    let mut font = LoadedFont::new_placeholder("Helvetica".into());
    font.encoding = Some(encoding);
    assert_eq!(font.decode_to_string(b"ABC"), "ffiA\u{301}B😀");
}

#[test]
fn glyph_components_share_suffix_and_first_scalar_rules() {
    for (name, text) in [
        ("f_f_i.alt", "ffi"),
        ("uni00410042_u1F600", "AB😀"),
        ("unknown__A_B.alt_C", "AB"),
        ("a19_A", "A"),
    ] {
        assert_eq!(glyph_name_to_string(name).as_deref(), Some(text), "{name}");
        assert_eq!(glyph_name_to_char(name), text.chars().next(), "{name}");
    }
    for name in ["unknown__missing", ".notdef_A", "_"] {
        assert_eq!(glyph_name_to_string(name), None);
        assert_eq!(glyph_name_to_char(name), None);
    }
    assert_eq!(
        zapf_dingbats_glyph_name_to_string("a19_A.a20").as_deref(),
        Some("✓A")
    );
    assert_eq!(zapf_dingbats_glyph_name_to_char("a19_A.a20"), Some('✓'));
}
