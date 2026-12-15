//! Font parsing and metrics.
//!
//! Layout does not scan system fonts; it only fetches bytes through
//! [`FontProvider`]. Each "family + bold + italic" combination is parsed once,
//! caching the glyph ids and widths of the characters used as em ratios, so
//! later line layout no longer touches the font files.
//!
//! A style may declare fallback families (a Latin face for Latin text next to an
//! East Asian face for CJK, as both DOCX and PPTX do). Each of those families is
//! resolved as a face of its own, and a character the primary face lacks is taken
//! from the first family in that order that has it, before the provider's generic
//! face is used at all.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ofdbox_folio_ir::{FontAsset, FontProvider, FontRequest};
use ttf_parser::Face;

/// The glyph that draws `ch`: the Unicode cmap when the face has one, otherwise
/// the Windows symbol cmap of a symbol face (Wingdings and friends), where the
/// glyphs live at U+F020..U+F0FF while a deck names a symbol by its low code
/// point (`U+009F` is the bullet of a Wingdings list).
fn glyph_of(face: &Face, ch: char) -> Option<ttf_parser::GlyphId> {
    if let Some(glyph) = face.glyph_index(ch) {
        return Some(glyph);
    }
    let code = u32::from(ch);
    let code = if code <= 0xFF { 0xF000 + code } else { code };
    let cmap = face.tables().cmap?;
    for subtable in cmap.subtables {
        if subtable.is_unicode() {
            continue;
        }
        if subtable.platform_id == ttf_parser::PlatformId::Windows
            && subtable.encoding_id == 0
            && let Some(glyph) = subtable.glyph_index(code)
        {
            return Some(glyph);
        }
    }
    None
}

/// Font key: family name + bold + italic.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FontKey {
    /// Preferred family name.
    pub family: String,
    /// Bold.
    pub bold: bool,
    /// Italic.
    pub italic: bool,
}

impl FontKey {
    /// Build a font key from a text style.
    pub fn new(family: &str, bold: bool, italic: bool) -> Self {
        Self {
            family: family.to_owned(),
            bold,
            italic,
        }
    }
}

/// Which face of the family chain supplies a character.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GlyphSource {
    /// The style's own family.
    Primary,
    /// A family declared in the style's fallback list.
    Family(FontKey),
    /// The provider's generic face, requested without a family name.
    Generic,
}

/// Metrics result for a single font.
pub(crate) struct FontData {
    /// Font bytes, used to construct font resources for the Fixed IR.
    pub bytes: Arc<[u8]>,
    /// Face index within the collection.
    pub face_index: u32,
    /// Family name.
    pub family: String,

    /// Character to em advance.
    advances: HashMap<char, f64>,
    /// Character to glyph id.
    glyphs: HashMap<char, u32>,
    /// Characters missing from the font.
    missing: HashSet<char>,
    /// Ascender height (em).
    pub ascender: f64,
    /// Descender height (em, negative).
    pub descender: f64,
    /// Line gap (em).
    pub line_gap: f64,
}

impl FontData {
    /// Build the font resource used by the Fixed IR.
    pub fn asset(&self) -> FontAsset {
        FontAsset::new(Arc::clone(&self.bytes), self.face_index).with_family(self.family.clone())
    }

    /// The character's em advance; when the glyph is missing, falls back to 0.5
    /// em.
    pub fn advance(&self, ch: char) -> f64 {
        self.advances.get(&ch).copied().unwrap_or(0.5)
    }

    /// Glyph id; 0 (.notdef) when the glyph is missing.
    pub fn glyph(&self, ch: char) -> u32 {
        self.glyphs.get(&ch).copied().unwrap_or(0)
    }

    /// Whether the font is missing this character.
    pub fn is_missing(&self, ch: char) -> bool {
        self.missing.contains(&ch)
    }

    /// Height of single-spaced line (em): ascent - descent + lineGap.
    pub fn line_height(&self) -> f64 {
        (self.ascender - self.descender + self.line_gap).max(0.5)
    }
}

/// Resolve and cache fonts by family name.
#[derive(Default)]
pub(crate) struct FontStore {
    fonts: HashMap<FontKey, Option<FontData>>,
    /// Per-glyph fallbacks of a font, in the order its style declares them.
    chains: HashMap<FontKey, Vec<FontKey>>,
    /// The provider's generic face, used only when no declared family has the
    /// glyph.
    fallback: Option<FontData>,
}

impl FontStore {
    /// Pre-resolve a batch of fonts: `chars` is the set of characters that will
    /// be used.
    pub fn prepare(
        &mut self,
        provider: &mut dyn FontProvider,
        key: &FontKey,
        fallbacks: &[String],
        chars: &HashSet<char>,
    ) {
        if self.fonts.contains_key(key) {
            return;
        }
        let bytes = self.load(provider, key, fallbacks);
        let data = bytes.and_then(|bytes| Self::build(bytes, key, chars));
        self.fonts.insert(key.clone(), data);
        self.prepare_chain(provider, key, fallbacks, chars);
    }

    /// Resolve the declared fallback families as faces of their own, so a
    /// character the primary face lacks can be taken from them one at a time.
    fn prepare_chain(
        &mut self,
        provider: &mut dyn FontProvider,
        key: &FontKey,
        fallbacks: &[String],
        chars: &HashSet<char>,
    ) {
        let mut chain = Vec::new();
        for family in fallbacks {
            if family.is_empty() || family == &key.family {
                continue;
            }
            let fallback_key = FontKey::new(family, key.bold, key.italic);
            if !self.fonts.contains_key(&fallback_key) {
                let bytes = Self::load_family(provider, &fallback_key);
                let data = bytes.and_then(|bytes| Self::build(bytes, &fallback_key, chars));
                self.fonts.insert(fallback_key.clone(), data);
            }
            let (Some(primary), Some(fallback)) = (self.get(key), self.get(&fallback_key)) else {
                continue;
            };
            // A provider may hand back the same program for every family name;
            // a second face over the same bytes would only split text runs.
            if Arc::ptr_eq(&primary.bytes, &fallback.bytes) {
                continue;
            }
            // Only keep a face that covers something in use.
            if chars.iter().all(|ch| fallback.is_missing(*ch)) {
                continue;
            }
            chain.push(fallback_key);
        }
        self.chains.insert(key.clone(), chain);
    }

    /// Pre-resolve the fallback font: a request without a family name, leaving
    /// it to the provider to return a generic font.
    pub fn prepare_fallback(&mut self, provider: &mut dyn FontProvider, chars: &HashSet<char>) {
        if self.fallback.is_some() {
            return;
        }
        let request = FontRequest::default();
        let Ok(Some(bytes)) = provider.load(&request) else {
            return;
        };
        let key = FontKey::new("", false, false);
        self.fallback = Self::build(bytes, &key, chars);
    }

    /// The fallback font.
    pub fn fallback(&self) -> Option<&FontData> {
        self.fallback.as_ref()
    }

    /// Fetch an already resolved font.
    pub fn get(&self, key: &FontKey) -> Option<&FontData> {
        self.fonts.get(key).and_then(Option::as_ref)
    }

    /// The face that will supply `ch`: the style's own family first, then its
    /// declared fallbacks in order, then the generic face.
    pub fn face_for(&self, key: &FontKey, ch: char) -> Option<(&FontData, GlyphSource)> {
        if let Some(data) = self.get(key)
            && !data.is_missing(ch)
        {
            return Some((data, GlyphSource::Primary));
        }
        for fallback in self.chains.get(key).into_iter().flatten() {
            if let Some(data) = self.get(fallback)
                && !data.is_missing(ch)
            {
                return Some((data, GlyphSource::Family(fallback.clone())));
            }
        }
        if let Some(data) = self.fallback()
            && !data.is_missing(ch)
        {
            return Some((data, GlyphSource::Generic));
        }
        None
    }

    /// The character's em advance in the face that will draw it, and whether no
    /// face has it.
    pub fn advance(&self, key: &FontKey, ch: char) -> (f64, bool) {
        match self.face_for(key, ch) {
            Some((data, _)) => (data.advance(ch), false),
            None => (0.5, true),
        }
    }

    /// The advance of a character that must come from the East Asian face: a
    /// space that follows Chinese text is as wide as the East Asian face makes
    /// it, which is much wider than the Latin face's space.
    pub fn advance_east_asian(&self, key: &FontKey, ch: char) -> (f64, bool) {
        for fallback in self.chains.get(key).into_iter().flatten() {
            if let Some(data) = self.get(fallback)
                && !data.is_missing(ch)
            {
                return (data.advance(ch), false);
            }
        }
        self.advance(key, ch)
    }

    fn load(
        &self,
        provider: &mut dyn FontProvider,
        key: &FontKey,
        fallbacks: &[String],
    ) -> Option<Arc<[u8]>> {
        let mut candidates = Vec::with_capacity(fallbacks.len() + 1);
        candidates.push(key.family.as_str());
        candidates.extend(fallbacks.iter().map(String::as_str));
        for family in candidates {
            if family.is_empty() {
                continue;
            }
            let request = FontRequest {
                family_name: Some(family),
                font_name: Some(family),
                bold: key.bold,
                italic: key.italic,
                ..FontRequest::default()
            };
            if let Ok(Some(bytes)) = provider.load(&request) {
                return Some(bytes);
            }
        }
        // When the family name is unavailable, degrade to "any available font";
        // the caller supplies the fallback.
        let request = FontRequest {
            bold: key.bold,
            italic: key.italic,
            ..FontRequest::default()
        };
        provider.load(&request).ok().flatten()
    }

    /// Ask for exactly this family, without falling through to another one: a
    /// declared fallback that the provider cannot supply is simply skipped.
    fn load_family(provider: &mut dyn FontProvider, key: &FontKey) -> Option<Arc<[u8]>> {
        let request = FontRequest {
            family_name: Some(key.family.as_str()),
            font_name: Some(key.family.as_str()),
            bold: key.bold,
            italic: key.italic,
            ..FontRequest::default()
        };
        provider.load(&request).ok().flatten()
    }

    fn build(bytes: Arc<[u8]>, key: &FontKey, chars: &HashSet<char>) -> Option<FontData> {
        let index = FACE_INDEX;
        // `Face` borrows the font bytes, so compute all metrics before moving
        // `bytes`.
        let (advances, glyphs, missing, ascender, descender, line_gap) = {
            let face = Face::parse(&bytes, index).ok()?;
            let units = f64::from(face.units_per_em()).max(1.0);
            let ascender = f64::from(face.ascender()) / units;
            let descender = f64::from(face.descender()) / units;
            let line_gap = f64::from(face.line_gap()) / units;
            let mut advances = HashMap::with_capacity(chars.len());
            let mut glyphs = HashMap::with_capacity(chars.len());
            let mut missing = HashSet::new();
            for ch in chars {
                match glyph_of(&face, *ch) {
                    Some(glyph) => {
                        let advance = face
                            .glyph_hor_advance(glyph)
                            .map(|advance| f64::from(advance) / units)
                            .unwrap_or(0.5);
                        advances.insert(*ch, advance);
                        glyphs.insert(*ch, u32::from(glyph.0));
                    }
                    None => {
                        missing.insert(*ch);
                    }
                }
            }
            (advances, glyphs, missing, ascender, descender, line_gap)
        };
        Some(FontData {
            bytes,
            face_index: index,
            family: key.family.clone(),
            advances,
            glyphs,
            missing,
            ascender,
            descender,
            line_gap,
        })
    }
}

/// Always take the first face in a font collection.
const FACE_INDEX: u32 = 0;

#[cfg(test)]
mod tests {
    use super::{Face, glyph_of};

    /// A Wingdings list names its bullet by a low code point (`U+009F`); the
    /// glyph lives at U+F09F in the symbol font. The test only runs where the
    /// font is installed, which is the case for the Windows samples.
    #[test]
    fn a_symbol_font_maps_low_code_points() {
        let Ok(bytes) = std::fs::read("C:\\Windows\\Fonts\\wingding.ttf") else {
            return;
        };
        let face = Face::parse(&bytes, 0).expect("wingdings");
        assert!(glyph_of(&face, '\u{9F}').is_some());
        assert!(glyph_of(&face, '\u{D8}').is_some());
        assert!(glyph_of(&face, '\u{F09F}').is_some());
    }
}
