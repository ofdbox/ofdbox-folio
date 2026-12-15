//! Script classification for East Asian typography.
//!
//! Word and PowerPoint set a small gap between East Asian and Western text
//! (`w:autoSpaceDE`, `w:autoSpaceDN`, and PowerPoint's Asian typography), so a
//! Chinese sentence with a Latin word or a number in it does not read as one
//! solid block of glyphs.

/// The gap between East Asian and Western text, in em.
const GAP_EM: f64 = 0.125;

/// The gap for a font size in millimeters.
pub(crate) fn gap(size: f64) -> f64 {
    GAP_EM * size
}

/// Whether the character belongs to an East Asian script: ideographs, kana,
/// hangul and the punctuation that goes with them.
pub(crate) fn is_east_asian(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1100..=0x11FF        // Hangul Jamo
            | 0x2E80..=0x2EFF  // CJK radicals
            | 0x3000..=0x303F  // CJK punctuation
            | 0x3040..=0x30FF  // Hiragana and Katakana
            | 0x3100..=0x312F  // Bopomofo
            | 0x3130..=0x318F  // Hangul compatibility Jamo
            | 0x31C0..=0x31EF  // CJK strokes
            | 0x3200..=0x32FF  // Enclosed CJK letters and months
            | 0x3400..=0x4DBF  // CJK extension A
            | 0x4E00..=0x9FFF  // CJK unified ideographs
            | 0xA960..=0xA97F  // Hangul Jamo extended A
            | 0xAC00..=0xD7AF  // Hangul syllables
            | 0xF900..=0xFAFF  // CJK compatibility ideographs
            | 0xFE30..=0xFE4F  // CJK compatibility forms
            | 0xFF00..=0xFF60  // Fullwidth forms
            | 0xFFE0..=0xFFE6  // Fullwidth signs
            | 0x20000..=0x2FA1F // CJK extensions B to F
    )
}

/// Whether the character is Western text: Latin, Greek and Cyrillic letters,
/// digits, and the punctuation writers put next to them. The Latin-1 punctuation
/// (the middle dot of "主题色 · 形状", say) counts as Western too.
pub(crate) fn is_western(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || ch.is_ascii_punctuation()
        || matches!(
            ch as u32,
            0x00A1..=0x00BF   // Latin-1 punctuation (including the middle dot)
                | 0x00C0..=0x024F // Latin extended A and B
                | 0x0370..=0x03FF // Greek
                | 0x0400..=0x04FF // Cyrillic
                | 0x1E00..=0x1EFF // Latin extended additional
        )
}

/// Whether a gap belongs between the two characters. A space already separates
/// them, so no gap is added around one.
pub(crate) fn needs_gap(previous: char, next: char) -> bool {
    if previous.is_whitespace() || next.is_whitespace() {
        return false;
    }
    (is_east_asian(previous) && is_western(next)) || (is_western(previous) && is_east_asian(next))
}

#[cfg(test)]
mod tests {
    use super::{is_east_asian, is_western, needs_gap};

    #[test]
    fn scripts_are_classified() {
        for ch in ['中', '文', 'あ', 'ア', '한', '、', '。', '（', '）', '　'] {
            assert!(is_east_asian(ch), "{ch} should be East Asian");
            assert!(!is_western(ch), "{ch} should not be Western");
        }
        for ch in ['A', 'z', '0', '9', '/', '+', '-', '.', '·', 'é', 'Ω', 'Д'] {
            assert!(is_western(ch), "{ch} should be Western");
            assert!(!is_east_asian(ch), "{ch} should not be East Asian");
        }
    }

    #[test]
    fn a_gap_belongs_only_between_the_two_scripts() {
        assert!(needs_gap('中', 'A'));
        assert!(needs_gap('A', '中'));
        assert!(needs_gap('文', '1'));
        assert!(needs_gap('、', '+'));
        assert!(!needs_gap('中', '文'));
        assert!(!needs_gap('A', 'B'));
        assert!(!needs_gap('中', ' '));
        assert!(!needs_gap(' ', 'A'));
        // An ideographic space already separates the two.
        assert!(!needs_gap('中', '\u{3000}'));
    }
}
