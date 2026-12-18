//! The gap East Asian typography puts between Chinese and Latin text.

use std::sync::Arc;

use ofdbox_folio_ir::{
    Block, FlowDocument, FontError, FontFamily, FontProvider, FontRequest, Metadata, Paragraph,
    TextStyle, Twips,
};
use ofdbox_folio_layout::layout;

/// Serves the same font for every family, so a line's width depends only on the
/// characters in it.
struct SingleFont(Arc<[u8]>);

impl FontProvider for SingleFont {
    fn load(&mut self, _request: &FontRequest<'_>) -> Result<Option<Arc<[u8]>>, FontError> {
        Ok(Some(Arc::clone(&self.0)))
    }
}

/// Serves a Latin face for the named family and a Chinese face for the declared
/// fallback family.
struct TwoFonts {
    latin: Arc<[u8]>,
    cjk: Arc<[u8]>,
}

impl FontProvider for TwoFonts {
    fn load(&mut self, request: &FontRequest<'_>) -> Result<Option<Arc<[u8]>>, FontError> {
        match request.family_name {
            Some("CJK") => Ok(Some(Arc::clone(&self.cjk))),
            _ => Ok(Some(Arc::clone(&self.latin))),
        }
    }
}

/// A font with both Chinese and Latin glyphs; skip the test when there is none.
fn font() -> Option<Arc<[u8]>> {
    for path in [
        "C:/Windows/Fonts/simhei.ttf",
        "C:/Windows/Fonts/msyh.ttc",
        "C:/Windows/Fonts/simsun.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        "/System/Library/Fonts/PingFang.ttc",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            return Some(Arc::from(bytes));
        }
    }
    None
}

/// A Latin-only font; skip the test when there is none.
fn latin_font() -> Option<Arc<[u8]>> {
    for path in [
        "C:/Windows/Fonts/arial.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/System/Library/Fonts/Supplemental/Arial.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            return Some(Arc::from(bytes));
        }
    }
    None
}

/// Total advance of one line, in millimeters.
fn width(font: &Arc<[u8]>, text: &str) -> f64 {
    measure(&mut SingleFont(Arc::clone(font)), text)
}

fn measure(fonts: &mut dyn FontProvider, text: &str) -> f64 {
    let mut flow = FlowDocument::new(Metadata::default());
    flow.push(Block::Paragraph(Paragraph::plain(
        text,
        TextStyle {
            size: Twips::from_pt(20.0),
            family: FontFamily {
                name: "Latin".to_owned(),
                fallback: vec!["CJK".to_owned()],
            },
            ..TextStyle::default()
        },
    )));
    let fixed = layout(&flow, fonts).expect("layout");
    fixed.pages[0]
        .text
        .items
        .iter()
        .flat_map(|item| item.run.glyphs.iter())
        .map(|glyph| glyph.advance)
        .sum()
}

/// The gap the layout inserts between the characters of `text`, in millimeters.
fn gap(font: &Arc<[u8]>, first: &str, second: &str) -> f64 {
    width(font, &format!("{first}{second}")) - width(font, first) - width(font, second)
}

const SIZE_MM: f64 = 20.0 / 72.0 * 25.4;

#[test]
fn a_gap_joins_east_asian_and_western_text() {
    let Some(font) = font() else {
        return;
    };
    // An eighth of an em, in both directions.
    for (first, second) in [("中", "A"), ("A", "中"), ("文", "1"), ("、", "+")] {
        let gap = gap(&font, first, second);
        assert!(
            (gap - 0.125 * SIZE_MM).abs() < 0.01,
            "{first}|{second} should be one eighth of an em, measured {gap} mm"
        );
    }
}

#[test]
fn no_gap_between_two_characters_of_one_script() {
    let Some(font) = font() else {
        return;
    };
    for (first, second) in [("中", "文"), ("A", "B"), ("1", "2"), ("中", "、")] {
        let gap = gap(&font, first, second);
        assert!(
            gap.abs() < 0.01,
            "{first}|{second} should have no gap, measured {gap} mm"
        );
    }
}

#[test]
fn a_space_next_to_chinese_takes_the_east_asian_width() {
    let (Some(latin), Some(cjk)) = (latin_font(), font()) else {
        return;
    };
    let mut fonts = TwoFonts { latin, cjk };
    // The width each face gives a space, measured between two of its glyphs.
    let cjk_space = measure(&mut fonts, "中 中") - 2.0 * measure(&mut fonts, "中");
    let latin_space = measure(&mut fonts, "A A") - 2.0 * measure(&mut fonts, "A");
    assert!(cjk_space > 0.0 && latin_space > 0.0);
    // Font pairs differ by platform (SimHei/Arial, Noto CJK/DejaVu and so on),
    // and the CJK face's space is not guaranteed to be the wider one. The
    // context checks below verify which face supplies the space.
    for (left, right) in [("中", "A"), ("A", "中"), ("中", "中")] {
        let spaced = measure(&mut fonts, &format!("{left} {right}"));
        let expected = measure(&mut fonts, left) + cjk_space + measure(&mut fonts, right);
        assert!(
            (spaced - expected).abs() < 0.01,
            "{left} {right} should use the East Asian space: {spaced} vs {expected} mm"
        );
    }
}
