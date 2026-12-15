//! Per-glyph font fallback: switch to the fallback font when the primary font
//! lacks a glyph.

use std::sync::Arc;

use ofdbox_folio_ir::{
    Block, DiagnosticCode, FixedDocument, FlowDocument, FontError, FontFamily, FontProvider,
    FontRequest, Metadata, Paragraph, TextStyle, Twips,
};
use ofdbox_folio_layout::layout;

/// Return the Latin font when a family name is given, and the CJK fallback font
/// when none is given.
struct SplitFonts {
    latin: Arc<[u8]>,
    cjk: Option<Arc<[u8]>>,
}

impl FontProvider for SplitFonts {
    fn load(&mut self, request: &FontRequest<'_>) -> Result<Option<Arc<[u8]>>, FontError> {
        if request.family_name.is_some() {
            Ok(Some(Arc::clone(&self.latin)))
        } else {
            Ok(self.cjk.clone())
        }
    }
}

fn read_font(candidates: &[&str]) -> Option<Arc<[u8]>> {
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            return Some(Arc::from(bytes));
        }
    }
    None
}

/// Latin font (always present).
fn latin_font() -> Option<Arc<[u8]>> {
    read_font(&[
        "C:/Windows/Fonts/arial.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/System/Library/Fonts/Supplemental/Arial.ttf",
    ])
}

/// Font with CJK glyphs; skip the test when the machine has none.
fn cjk_font() -> Option<Arc<[u8]>> {
    read_font(&[
        "C:/Windows/Fonts/simhei.ttf",
        "C:/Windows/Fonts/simsun.ttc",
        "C:/Windows/Fonts/msyh.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        "/System/Library/Fonts/PingFang.ttc",
    ])
}

#[test]
fn missing_glyphs_use_the_fallback_font() {
    let Some(latin) = latin_font() else {
        return;
    };
    let Some(cjk) = cjk_font() else {
        return;
    };

    let mut flow = FlowDocument::new(Metadata::default());
    // The style specifies Arial (a Latin font) but the text is Chinese: glyphs
    // can only come from the fallback font.
    let mut paragraph = Paragraph::plain(
        "中文字形回退",
        TextStyle {
            size: Twips::from_pt(11.0),
            family: ofdbox_folio_ir::FontFamily::new("Arial"),
            ..TextStyle::default()
        },
    );
    paragraph.heading_level = None;
    flow.push(Block::Paragraph(paragraph));

    let mut fonts = SplitFonts {
        latin,
        cjk: Some(cjk),
    };
    let fixed = layout(&flow, &mut fonts).expect("layout");
    let page = &fixed.pages[0];

    // Every character in the text layer has a glyph (not .notdef).
    let glyphs: Vec<(char, u32)> = page
        .text
        .items
        .iter()
        .flat_map(|item| {
            item.run
                .text
                .chars()
                .zip(item.run.glyphs.iter().map(|glyph| glyph.id))
        })
        .collect();
    for ch in "中文字形回退".chars() {
        let id = glyphs
            .iter()
            .find(|(candidate, _)| *candidate == ch)
            .map(|(_, id)| *id)
            .unwrap_or_else(|| panic!("character {ch} is missing"));
        assert_ne!(
            id, 0,
            "character {ch} should come from the fallback font, not .notdef"
        );
    }
    assert!(
        !fixed
            .report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == DiagnosticCode::MissingFont),
        "a successful fallback should not report missing glyphs: {:?}",
        fixed.report.diagnostics
    );
}

#[test]
fn both_fonts_missing_keeps_text_layer_and_reports() {
    let Some(latin) = latin_font() else {
        return;
    };
    // The fallback font lacks these characters too (laying out Chinese with a
    // Latin font).
    let mut flow = FlowDocument::new(Metadata::default());
    flow.push(Block::Paragraph(Paragraph::plain(
        "中文",
        TextStyle {
            size: Twips::from_pt(11.0),
            family: ofdbox_folio_ir::FontFamily::new("Arial"),
            ..TextStyle::default()
        },
    )));
    let mut fonts = SplitFonts { latin, cjk: None };
    let fixed = layout(&flow, &mut fonts).expect("layout");
    // The text layer still keeps the characters (glyph id 0) and one missing-glyph
    // diagnostic is reported.
    let text: String = fixed.pages[0]
        .text
        .items
        .iter()
        .map(|item| item.run.text.as_str())
        .collect();
    assert_eq!(text, "中文");
    assert!(
        fixed
            .report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == DiagnosticCode::MissingFont),
        "a diagnostic should be reported when both fonts lack the glyphs"
    );
}

/// Serves the Latin face for every named family except the declared fallback
/// family, which gets its own CJK face; a request without a family name gets the
/// generic face (when there is one).
struct ChainedFonts {
    latin: Arc<[u8]>,
    declared: Option<Arc<[u8]>>,
    generic: Option<Arc<[u8]>>,
}

impl FontProvider for ChainedFonts {
    fn load(&mut self, request: &FontRequest<'_>) -> Result<Option<Arc<[u8]>>, FontError> {
        match request.family_name {
            Some("ChainFallback") => Ok(self.declared.clone()),
            Some(_) => Ok(Some(Arc::clone(&self.latin))),
            None => Ok(self.generic.clone()),
        }
    }
}

/// A second CJK face, so a test can tell the declared family from the generic one.
fn other_cjk_font() -> Option<Arc<[u8]>> {
    read_font(&[
        "C:/Windows/Fonts/simsun.ttc",
        "C:/Windows/Fonts/msyh.ttc",
        "C:/Windows/Fonts/simhei.ttf",
        "/usr/share/fonts/opentype/noto/NotoSerifCJK-Regular.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
    ])
}

/// One paragraph of Chinese set in a Latin family with a declared CJK fallback.
fn chained_flow(family: FontFamily) -> FlowDocument {
    let mut flow = FlowDocument::new(Metadata::default());
    flow.push(Block::Paragraph(Paragraph::plain(
        "中文字形回退",
        TextStyle {
            size: Twips::from_pt(11.0),
            family,
            ..TextStyle::default()
        },
    )));
    flow
}

/// The families of the fonts the text layer references.
fn drawn_families(document: &FixedDocument) -> Vec<String> {
    document.pages[0]
        .text
        .items
        .iter()
        .filter_map(|item| item.font.family.clone())
        .collect()
}

fn assert_every_character_has_a_glyph(document: &FixedDocument) {
    let glyphs: Vec<(char, u32)> = document.pages[0]
        .text
        .items
        .iter()
        .flat_map(|item| {
            item.run
                .text
                .chars()
                .zip(item.run.glyphs.iter().map(|glyph| glyph.id))
        })
        .collect();
    for ch in "中文字形回退".chars() {
        let id = glyphs
            .iter()
            .find(|(candidate, _)| *candidate == ch)
            .map(|(_, id)| *id)
            .unwrap_or_else(|| panic!("character {ch} is missing"));
        assert_ne!(id, 0, "character {ch} should have a glyph");
    }
}

#[test]
fn a_declared_fallback_family_supplies_the_missing_glyphs() {
    let Some(latin) = latin_font() else {
        return;
    };
    let Some(cjk) = cjk_font() else {
        return;
    };
    let mut fonts = ChainedFonts {
        latin,
        declared: Some(cjk),
        // No generic face at all: only the declared family can supply the glyphs.
        generic: None,
    };
    let flow = chained_flow(FontFamily {
        name: "Arial".to_owned(),
        fallback: vec!["ChainFallback".to_owned()],
    });
    let fixed = layout(&flow, &mut fonts).expect("layout");

    assert_every_character_has_a_glyph(&fixed);
    let families = drawn_families(&fixed);
    assert!(
        families.iter().all(|family| family == "ChainFallback"),
        "the declared fallback should draw the text: {families:?}"
    );
    assert!(
        !fixed
            .report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == DiagnosticCode::MissingFont),
        "a successful fallback should not report missing glyphs"
    );
}

#[test]
fn a_declared_fallback_family_wins_over_the_generic_face() {
    let (Some(latin), Some(declared), Some(generic)) =
        (latin_font(), cjk_font(), other_cjk_font())
    else {
        return;
    };
    let mut fonts = ChainedFonts {
        latin,
        declared: Some(declared),
        generic: Some(generic),
    };
    let flow = chained_flow(FontFamily {
        name: "Arial".to_owned(),
        fallback: vec!["ChainFallback".to_owned()],
    });
    let fixed = layout(&flow, &mut fonts).expect("layout");

    assert_every_character_has_a_glyph(&fixed);
    let families = drawn_families(&fixed);
    assert!(
        families.iter().all(|family| family == "ChainFallback"),
        "the declared family should take precedence over the generic face: {families:?}"
    );
}

#[test]
fn an_unavailable_declared_family_falls_through_to_the_generic_face() {
    let Some(latin) = latin_font() else {
        return;
    };
    let Some(cjk) = cjk_font() else {
        return;
    };
    let mut fonts = ChainedFonts {
        latin,
        declared: None,
        generic: Some(cjk),
    };
    let flow = chained_flow(FontFamily {
        name: "Arial".to_owned(),
        fallback: vec!["ChainFallback".to_owned()],
    });
    let fixed = layout(&flow, &mut fonts).expect("layout");

    assert_every_character_has_a_glyph(&fixed);
    assert!(
        !fixed
            .report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == DiagnosticCode::MissingFont),
        "the generic face should cover what the declared family could not"
    );
}
