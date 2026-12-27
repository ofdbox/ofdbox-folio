//! Theme parsing: colour scheme, font scheme and the colour map.
//!
//! A theme is shared by every slide through its master, so it is parsed once per
//! deck and handed to every part parser. Scheme colours resolve through the
//! master's `p:clrMap` (optionally overridden by a layout or slide) into the
//! theme's twelve colour slots, and theme font references (`+mn-lt`) resolve into
//! the major/minor font sets.

use ofdbox_folio_ir::Rgba;
use quick_xml::events::BytesStart;

use crate::PptxError;
use crate::xml::{XmlReader, attr, skip_element, xml_error};

/// One of the twelve colour slots of a theme's colour scheme.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ThemeSlot {
    /// Dark 1.
    Dk1,
    /// Light 1.
    Lt1,
    /// Dark 2.
    Dk2,
    /// Light 2.
    Lt2,
    /// Accent 1.
    Accent1,
    /// Accent 2.
    Accent2,
    /// Accent 3.
    Accent3,
    /// Accent 4.
    Accent4,
    /// Accent 5.
    Accent5,
    /// Accent 6.
    Accent6,
    /// Hyperlink.
    Hlink,
    /// Followed hyperlink.
    FolHlink,
}

impl ThemeSlot {
    /// Index into [`Theme::colors`].
    pub fn index(self) -> usize {
        match self {
            Self::Dk1 => 0,
            Self::Lt1 => 1,
            Self::Dk2 => 2,
            Self::Lt2 => 3,
            Self::Accent1 => 4,
            Self::Accent2 => 5,
            Self::Accent3 => 6,
            Self::Accent4 => 7,
            Self::Accent5 => 8,
            Self::Accent6 => 9,
            Self::Hlink => 10,
            Self::FolHlink => 11,
        }
    }

    /// Parse a scheme slot name such as `dk1` or `accent3`.
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "dk1" => Self::Dk1,
            "lt1" => Self::Lt1,
            "dk2" => Self::Dk2,
            "lt2" => Self::Lt2,
            "accent1" => Self::Accent1,
            "accent2" => Self::Accent2,
            "accent3" => Self::Accent3,
            "accent4" => Self::Accent4,
            "accent5" => Self::Accent5,
            "accent6" => Self::Accent6,
            "hlink" => Self::Hlink,
            "folHlink" => Self::FolHlink,
            _ => return None,
        })
    }
}

/// A major or minor font set.
#[derive(Clone, Debug, Default)]
pub(crate) struct ThemeFontSet {
    /// Latin face.
    pub latin: Option<String>,
    /// East Asian face.
    pub ea: Option<String>,
    /// Complex-script face.
    pub cs: Option<String>,
}

/// A presentation theme.
#[derive(Clone, Debug, Default)]
pub(crate) struct Theme {
    /// Colour per slot; `None` when the theme does not define it.
    pub colors: [Option<Rgba>; 12],
    /// Major font set.
    pub major: Option<ThemeFontSet>,
    /// Minor font set.
    pub minor: Option<ThemeFontSet>,
    /// Raw `a:fillStyleLst` entries of the format scheme.
    pub fill_styles: Vec<String>,
    /// Raw `a:bgFillStyleLst` entries of the format scheme.
    pub background_fill_styles: Vec<String>,
}

impl Theme {
    /// The colour of a slot.
    pub fn color(&self, slot: ThemeSlot) -> Option<Rgba> {
        self.colors[slot.index()].clone()
    }

    /// The fill a style-matrix index names, as the XML of its element.
    ///
    /// `1` to `999` index `a:fillStyleLst`; `1001` to `1003` index
    /// `a:bgFillStyleLst`. The fill is returned as source XML because a style
    /// leaves its main colour open (`phClr`) until a `p:bgRef` supplies one.
    pub fn fill_style(&self, index: u64) -> Option<&str> {
        let list = if index >= 1001 {
            &self.background_fill_styles
        } else {
            &self.fill_styles
        };
        let offset = if index >= 1001 {
            index - 1001
        } else {
            index.checked_sub(1)?
        };
        list.get(usize::try_from(offset).ok()?).map(String::as_str)
    }

    /// Resolve a theme font reference such as `+mn-lt` or `+mj-ea`.
    ///
    /// `lt`, `ea` and `cs` select the Latin, East Asian and complex-script face;
    /// `mj` and `mn` select the major and minor set.
    pub fn font(&self, reference: &str) -> Option<String> {
        let reference = reference.trim();
        let mut characters = reference.strip_prefix('+')?.chars();
        let major = match characters.next()? {
            'm' | 'M' => match characters.next()? {
                'j' | 'J' => true,
                'n' | 'N' => false,
                _ => return None,
            },
            _ => return None,
        };
        // The reference is `+mj-lt`, `+mn-ea` or `+mn-cs`.
        let script: String = characters
            .collect::<String>()
            .trim_start_matches('-')
            .to_lowercase();
        let set = if major {
            self.major.as_ref()
        } else {
            self.minor.as_ref()
        }?
        .clone();
        match script.as_str() {
            "lt" => set.latin,
            "ea" => set.ea,
            "cs" => set.cs,
            _ => None,
        }
    }

    /// Parse a `theme` part.
    pub fn parse(text: &str) -> Result<Self, PptxError> {
        let mut reader = XmlReader::from_str(text);
        let mut theme = Self::default();
        loop {
            match reader.read_event().map_err(xml_error)? {
                quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                    "clrScheme" => parse_color_scheme(&mut reader, &mut theme)?,
                    "majorFont" => theme.major = Some(parse_font_set(&mut reader)?),
                    "minorFont" => theme.minor = Some(parse_font_set(&mut reader)?),
                    "fmtScheme" => parse_format_scheme(&mut reader, text, &mut theme)?,
                    // Theme variants are extra colour schemes and colour maps
                    // PowerPoint only uses when a slide picks one; the deck's
                    // own scheme is the one under `a:themeElements`.
                    "extraClrSchemeLst" => skip_element(&mut reader, &element)?,
                    // Descend without skipping: the scheme and font sets live
                    // under `a:themeElements`, and their handlers consume their
                    // own subtrees.
                    _ => {}
                },
                quick_xml::events::Event::Empty(element) => match element.local_name().as_ref() {
                    "majorFont" => theme.major = Some(ThemeFontSet::default()),
                    "minorFont" => theme.minor = Some(ThemeFontSet::default()),
                    _ => {}
                },
                quick_xml::events::Event::Eof => return Ok(theme),
                _ => {}
            }
        }
    }
}

/// Read `a:fmtScheme`, keeping the two fill lists as source XML.
fn parse_format_scheme(
    reader: &mut XmlReader<'_>,
    text: &str,
    theme: &mut Theme,
) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "fillStyleLst" => parse_fill_style_list(reader, text, &mut theme.fill_styles)?,
                "bgFillStyleLst" => {
                    parse_fill_style_list(reader, text, &mut theme.background_fill_styles)?
                }
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::End(_) => return Ok(()),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(
                    "a:fmtScheme has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    }
}

/// Record each fill element of a style list verbatim.
fn parse_fill_style_list(
    reader: &mut XmlReader<'_>,
    text: &str,
    fills: &mut Vec<String>,
) -> Result<(), PptxError> {
    loop {
        // `buffer_position` before the read is the offset of this tag's `<`.
        let start = reader.buffer_position() as usize;
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => {
                skip_element(reader, &element)?;
                let end = reader.buffer_position() as usize;
                fills.push(text[start..end].to_owned());
            }
            quick_xml::events::Event::Empty(_) => {
                let end = reader.buffer_position() as usize;
                fills.push(text[start..end].to_owned());
            }
            quick_xml::events::Event::End(_) => return Ok(()),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(
                    "a:fillStyleLst has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    }
}

fn parse_color_scheme(reader: &mut XmlReader<'_>, theme: &mut Theme) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => {
                if let Some(slot) = ThemeSlot::from_name(element.local_name().as_ref()) {
                    theme.colors[slot.index()] = read_scheme_color(reader)?;
                } else {
                    skip_element(reader, &element)?;
                }
            }
            quick_xml::events::Event::End(_) => return Ok(()),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(
                    "a:clrScheme has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    }
}

/// Read the colour element inside a scheme slot, consuming the slot's end tag.
fn read_scheme_color(reader: &mut XmlReader<'_>) -> Result<Option<Rgba>, PptxError> {
    let mut color = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => {
                if color.is_none() {
                    color = scheme_color_element(&element);
                }
                skip_element(reader, &element)?;
            }
            quick_xml::events::Event::Empty(element) => {
                if color.is_none() {
                    color = scheme_color_element(&element);
                }
            }
            quick_xml::events::Event::End(_) => return Ok(color),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(
                    "a:clrScheme slot has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    }
}

fn scheme_color_element(element: &BytesStart<'_>) -> Option<Rgba> {
    match element.local_name().as_ref() {
        "srgbClr" => attr(element, "val").and_then(|value| crate::shape::hex_color(&value)),
        "sysClr" => {
            let name = attr(element, "val").unwrap_or_default();
            attr(element, "lastClr")
                .and_then(|value| crate::shape::hex_color(&value))
                .or(match name.as_str() {
                    "windowText" => Some(Rgba::BLACK),
                    "window" => Some(Rgba::WHITE),
                    _ => None,
                })
        }
        "prstClr" => attr(element, "val").and_then(|value| crate::shape::preset_color(&value)),
        _ => None,
    }
}

fn parse_font_set(reader: &mut XmlReader<'_>) -> Result<ThemeFontSet, PptxError> {
    let mut set = ThemeFontSet::default();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => {
                apply_font_element(&mut set, &element);
                skip_element(reader, &element)?;
            }
            quick_xml::events::Event::Empty(element) => apply_font_element(&mut set, &element),
            quick_xml::events::Event::End(_) => return Ok(set),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(
                    "a:majorFont has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    }
}

fn apply_font_element(set: &mut ThemeFontSet, element: &BytesStart<'_>) {
    let Some(typeface) = attr(element, "typeface").filter(|value| !value.trim().is_empty()) else {
        return;
    };
    let typeface = typeface.trim().to_owned();
    match element.local_name().as_ref() {
        "latin" => set.latin = Some(typeface),
        "ea" => set.ea = Some(typeface),
        "cs" => set.cs = Some(typeface),
        // Script-specific faces: Chinese documents rely on `script="Hans"`
        // instead of filling in `a:ea`.
        "font" => {
            let script = attr(element, "script").unwrap_or_default();
            if matches!(script.as_str(), "Hans" | "Hant" | "Jpan" | "Hang") && set.ea.is_none() {
                set.ea = Some(typeface);
            }
        }
        _ => {}
    }
}

/// The master's colour map, mapping scheme names (`bg1`, `tx1`, ...) onto theme
/// slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ColorMap {
    /// Background 1.
    pub bg1: ThemeSlot,
    /// Text 1.
    pub tx1: ThemeSlot,
    /// Background 2.
    pub bg2: ThemeSlot,
    /// Text 2.
    pub tx2: ThemeSlot,
    /// Accent 1.
    pub accent1: ThemeSlot,
    /// Accent 2.
    pub accent2: ThemeSlot,
    /// Accent 3.
    pub accent3: ThemeSlot,
    /// Accent 4.
    pub accent4: ThemeSlot,
    /// Accent 5.
    pub accent5: ThemeSlot,
    /// Accent 6.
    pub accent6: ThemeSlot,
    /// Hyperlink.
    pub hlink: ThemeSlot,
    /// Followed hyperlink.
    pub fol_hlink: ThemeSlot,
}

impl Default for ColorMap {
    fn default() -> Self {
        Self {
            bg1: ThemeSlot::Lt1,
            tx1: ThemeSlot::Dk1,
            bg2: ThemeSlot::Lt2,
            tx2: ThemeSlot::Dk2,
            accent1: ThemeSlot::Accent1,
            accent2: ThemeSlot::Accent2,
            accent3: ThemeSlot::Accent3,
            accent4: ThemeSlot::Accent4,
            accent5: ThemeSlot::Accent5,
            accent6: ThemeSlot::Accent6,
            hlink: ThemeSlot::Hlink,
            fol_hlink: ThemeSlot::FolHlink,
        }
    }
}

impl ColorMap {
    /// Read a `p:clrMap` or `p:overrideClrMapping` element's attributes.
    pub fn parse(element: &BytesStart<'_>) -> Self {
        let mut map = Self::default();
        let slot = |name: &str, current: ThemeSlot| {
            attr(element, name)
                .and_then(|value| ThemeSlot::from_name(&value))
                .unwrap_or(current)
        };
        map.bg1 = slot("bg1", map.bg1);
        map.tx1 = slot("tx1", map.tx1);
        map.bg2 = slot("bg2", map.bg2);
        map.tx2 = slot("tx2", map.tx2);
        map.accent1 = slot("accent1", map.accent1);
        map.accent2 = slot("accent2", map.accent2);
        map.accent3 = slot("accent3", map.accent3);
        map.accent4 = slot("accent4", map.accent4);
        map.accent5 = slot("accent5", map.accent5);
        map.accent6 = slot("accent6", map.accent6);
        map.hlink = slot("hlink", map.hlink);
        map.fol_hlink = slot("folHlink", map.fol_hlink);
        map
    }

    /// The theme slot for a scheme colour name such as `tx1` or `accent3`.
    pub fn slot(&self, name: &str) -> Option<ThemeSlot> {
        Some(match name {
            "bg1" => self.bg1,
            "tx1" => self.tx1,
            "bg2" => self.bg2,
            "tx2" => self.tx2,
            "accent1" => self.accent1,
            "accent2" => self.accent2,
            "accent3" => self.accent3,
            "accent4" => self.accent4,
            "accent5" => self.accent5,
            "accent6" => self.accent6,
            "hlink" => self.hlink,
            "folHlink" => self.fol_hlink,
            _ => return None,
        })
    }
}

/// Find the colour map declared in a part.
///
/// A master carries `p:clrMap`; a layout or slide carries `p:clrMapOvr`, whose
/// `a:masterClrMapping` child means "keep the master's". Returns `None` when the
/// part adds no mapping of its own.
pub(crate) fn scan_color_map(text: &str) -> Option<ColorMap> {
    let mut reader = XmlReader::from_str(text);
    loop {
        match reader.read_event().ok()? {
            quick_xml::events::Event::Start(element) | quick_xml::events::Event::Empty(element) => {
                match element.local_name().as_ref() {
                    "clrMap" | "overrideClrMapping" => return Some(ColorMap::parse(&element)),
                    "masterClrMapping" => return None,
                    _ => {}
                }
            }
            quick_xml::events::Event::Eof => return None,
            _ => {}
        }
    }
}

/// Apply one DrawingML colour transform to a colour.
///
/// PowerPoint blends tint and shade towards white or black in linear light,
/// while the HSL transforms work on the sRGB colour: `lumMod`/`lumOff` move its
/// lightness, `satMod`/`satOff` scale the channels around that lightness, and a
/// saturation beyond full clamps each channel rather than the saturation.
/// The expected values in the tests come from PowerPoint's own rendering.
pub(crate) fn apply_color_transform(color: Rgba, name: &str, value: i64) -> Rgba {
    let amount = value as f64 / 100_000.0;
    match name {
        "alpha" | "alphaMod" => Rgba::new(
            color.r,
            color.g,
            color.b,
            ((f64::from(color.a) * amount).round() as u8).clamp(0, 255),
        ),
        "alphaOff" => Rgba::new(
            color.r,
            color.g,
            color.b,
            ((f64::from(color.a) + amount * 255.0).round() as u8).clamp(0, 255),
        ),
        "lumMod" | "lumOff" | "hueMod" | "hueOff" => {
            let (mut hue, saturation, mut luminance) = rgb_to_hsl(color.clone());
            match name {
                "lumMod" => luminance *= amount.max(0.0),
                "lumOff" => luminance += amount,
                "hueMod" => hue *= amount,
                "hueOff" => hue += amount,
                _ => {}
            }
            hsl_to_rgb(hue, saturation, luminance.clamp(0.0, 1.0), color.a)
        }
        "satMod" => scale_saturation(color, amount.max(0.0)),
        "satOff" => {
            let (_, saturation, _) = rgb_to_hsl(color.clone());
            let target = (saturation + amount).clamp(0.0, 1.0);
            let factor = if saturation > 0.0 {
                target / saturation
            } else {
                1.0
            };
            scale_saturation(color, factor)
        }
        "tint" => {
            // The value is the share of the original colour that is kept; the
            // rest is white, blended in linear light.
            let blend =
                |channel: u8| linear_to_srgb(srgb_to_linear(channel) * amount + (1.0 - amount));
            Rgba::new(blend(color.r), blend(color.g), blend(color.b), color.a)
        }
        "shade" => {
            let darken = |channel: u8| linear_to_srgb(srgb_to_linear(channel) * amount);
            Rgba::new(darken(color.r), darken(color.g), darken(color.b), color.a)
        }
        "inv" => Rgba::new(255 - color.r, 255 - color.g, 255 - color.b, color.a),
        "gray" => {
            let average =
                ((u16::from(color.r) + u16::from(color.g) + u16::from(color.b)) / 3) as u8;
            Rgba::new(average, average, average, color.a)
        }
        _ => color,
    }
}

/// Scale a colour's channels around its HSL lightness by `factor`.
fn scale_saturation(color: Rgba, factor: f64) -> Rgba {
    let maximum = f64::from(color.r.max(color.g).max(color.b)) / 255.0;
    let minimum = f64::from(color.r.min(color.g).min(color.b)) / 255.0;
    let lightness = (maximum + minimum) / 2.0;
    let scale = |channel: u8| {
        let value = lightness + (f64::from(channel) / 255.0 - lightness) * factor;
        (value * 255.0).round().clamp(0.0, 255.0) as u8
    };
    Rgba::new(scale(color.r), scale(color.g), scale(color.b), color.a)
}

/// Decode one sRGB channel to linear light, in `0.0..=1.0`.
fn srgb_to_linear(channel: u8) -> f64 {
    let value = f64::from(channel) / 255.0;
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

/// Encode linear light back to an sRGB channel.
fn linear_to_srgb(value: f64) -> u8 {
    let value = value.clamp(0.0, 1.0);
    let encoded = if value <= 0.0031308 {
        12.92 * value
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Convert to hue, saturation and luminance, each in `0.0..=1.0`.
fn rgb_to_hsl(color: Rgba) -> (f64, f64, f64) {
    let red = f64::from(color.r) / 255.0;
    let green = f64::from(color.g) / 255.0;
    let blue = f64::from(color.b) / 255.0;
    let max = red.max(green).max(blue);
    let min = red.min(green).min(blue);
    let luminance = (max + min) / 2.0;
    if (max - min).abs() < f64::EPSILON {
        return (0.0, 0.0, luminance);
    }
    let delta = max - min;
    let saturation = if luminance > 0.5 {
        delta / (2.0 - max - min)
    } else {
        delta / (max + min)
    };
    let hue = if max == red {
        ((green - blue) / delta + if green < blue { 6.0 } else { 0.0 }) / 6.0
    } else if max == green {
        ((blue - red) / delta + 2.0) / 6.0
    } else {
        ((red - green) / delta + 4.0) / 6.0
    };
    (hue, saturation, luminance)
}

/// Convert hue, saturation and luminance back to a colour.
fn hsl_to_rgb(hue: f64, saturation: f64, luminance: f64, alpha: u8) -> Rgba {
    let hue = hue.rem_euclid(1.0);
    let saturation = saturation.clamp(0.0, 1.0);
    let luminance = luminance.clamp(0.0, 1.0);
    let channel = |p: f64, q: f64, mut t: f64| {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        let value = if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 1.0 / 2.0 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        };
        (value * 255.0).round().clamp(0.0, 255.0) as u8
    };
    if saturation <= 0.0 {
        let level = (luminance * 255.0).round().clamp(0.0, 255.0) as u8;
        return Rgba::new(level, level, level, alpha);
    }
    let q = if luminance < 0.5 {
        luminance * (1.0 + saturation)
    } else {
        luminance + saturation - luminance * saturation
    };
    let p = 2.0 * luminance - q;
    Rgba::new(
        channel(p, q, hue + 1.0 / 3.0),
        channel(p, q, hue),
        channel(p, q, hue - 1.0 / 3.0),
        alpha,
    )
}

#[cfg(test)]
mod tests {
    use super::{ColorMap, Theme, ThemeSlot, apply_color_transform, hsl_to_rgb, rgb_to_hsl};
    use ofdbox_folio_ir::Rgba;

    const THEME: &str = r#"<a:theme xmlns:a="a" name="Office">
          <a:themeElements>
            <a:clrScheme name="Office">
              <a:dk1><a:sysClr val="windowText" lastClr="000000"/></a:dk1>
              <a:lt1><a:sysClr val="window" lastClr="FFFFFF"/></a:lt1>
              <a:dk2><a:srgbClr val="1F3864"/></a:dk2>
              <a:lt2><a:srgbClr val="E7E6E6"/></a:lt2>
              <a:accent1><a:srgbClr val="4472C4"/></a:accent1>
              <a:accent2><a:srgbClr val="ED7D31"/></a:accent2>
              <a:accent3><a:srgbClr val="A5A5A5"/></a:accent3>
              <a:accent4><a:srgbClr val="FFC000"/></a:accent4>
              <a:accent5><a:srgbClr val="5B9BD5"/></a:accent5>
              <a:accent6><a:srgbClr val="70AD47"/></a:accent6>
              <a:hlink><a:srgbClr val="0563C1"/></a:hlink>
              <a:folHlink><a:srgbClr val="954F72"/></a:folHlink>
            </a:clrScheme>
            <a:fontScheme name="Office">
              <a:majorFont><a:latin typeface="Calibri Light"/><a:ea typeface=""/>
                <a:font script="Hans" typeface="等线 Light"/></a:majorFont>
              <a:minorFont><a:latin typeface="Calibri"/><a:ea typeface=""/>
                <a:font script="Hans" typeface="等线"/></a:minorFont>
            </a:fontScheme>
          </a:themeElements>
        </a:theme>"#;

    #[test]
    fn reads_colour_scheme() {
        let theme = Theme::parse(THEME).expect("parse");
        assert_eq!(theme.color(ThemeSlot::Dk1), Some(Rgba::BLACK));
        assert_eq!(theme.color(ThemeSlot::Lt1), Some(Rgba::WHITE));
        assert_eq!(
            theme.color(ThemeSlot::Accent1),
            Some(Rgba::from_rgb(0x44, 0x72, 0xC4))
        );
        assert_eq!(
            theme.color(ThemeSlot::FolHlink),
            Some(Rgba::from_rgb(0x95, 0x4F, 0x72))
        );
    }

    #[test]
    fn theme_variants_do_not_replace_the_colour_scheme() {
        let text = THEME.replace(
            "</a:theme>",
            r#"<a:extraClrSchemeLst><a:extraClrScheme>
                 <a:clrScheme name="Variant">
                   <a:dk1><a:srgbClr val="111111"/></a:dk1>
                   <a:lt1><a:srgbClr val="FFFFCC"/></a:lt1>
                 </a:clrScheme>
               </a:extraClrScheme></a:extraClrSchemeLst></a:theme>"#,
        );
        let theme = Theme::parse(&text).expect("parse");
        // The deck's own scheme wins over the variants PowerPoint keeps for
        // switching a slide's theme.
        assert_eq!(theme.color(ThemeSlot::Lt1), Some(Rgba::WHITE));
        assert_eq!(
            theme.color(ThemeSlot::Accent1),
            Some(Rgba::from_rgb(0x44, 0x72, 0xC4))
        );
    }

    #[test]
    fn reads_font_scheme_including_chinese_scripts() {
        let theme = Theme::parse(THEME).expect("parse");
        assert_eq!(theme.font("+mj-lt").as_deref(), Some("Calibri Light"));
        assert_eq!(theme.font("+mn-lt").as_deref(), Some("Calibri"));
        // `a:ea` is empty, so the Hans script face is the East Asian font.
        assert_eq!(theme.font("+mn-ea").as_deref(), Some("等线"));
        assert_eq!(theme.font("+mj-ea").as_deref(), Some("等线 Light"));
        assert_eq!(theme.font("+mn-cs"), None);
        assert_eq!(theme.font("Calibri"), None);
    }

    #[test]
    fn colour_map_reads_overrides() {
        let mut reader = crate::xml::XmlReader::from_str(
            r#"<p:clrMap xmlns:p="p" bg1="dk1" tx1="lt1" bg2="dk2" tx2="lt2" accent1="accent3"/>"#,
        );
        let element = match reader.read_event().expect("event") {
            quick_xml::events::Event::Empty(element) => element,
            other => panic!("unexpected event {other:?}"),
        };
        let map = ColorMap::parse(&element);
        assert_eq!(map.bg1, ThemeSlot::Dk1);
        assert_eq!(map.tx1, ThemeSlot::Lt1);
        assert_eq!(map.accent1, ThemeSlot::Accent3);
        // Unspecified slots keep the default mapping.
        assert_eq!(map.accent2, ThemeSlot::Accent2);
        assert_eq!(map.slot("tx2"), Some(ThemeSlot::Lt2));
    }

    #[test]
    fn luminance_and_tint_transforms_work() {
        let color = Rgba::from_rgb(0x44, 0x72, 0xC4);
        let darker = apply_color_transform(color.clone(), "lumMod", 75_000);
        assert!(u16::from(darker.r) < u16::from(color.r));
        let lighter = apply_color_transform(color.clone(), "tint", 40_000);
        assert!(u16::from(lighter.r) > u16::from(color.r));
        let alpha = apply_color_transform(color.clone(), "alpha", 50_000);
        assert_eq!(alpha.a, 128);
        assert_eq!(
            apply_color_transform(color.clone(), "inv", 100_000).r,
            255 - color.r
        );
    }

    /// The transforms are applied in document order, the way a colour element
    /// lists them; these expectations are the pixels PowerPoint draws.
    fn transformed(base: (u8, u8, u8), steps: &[(&str, i64)]) -> (u8, u8, u8) {
        let mut color = Rgba::from_rgb(base.0, base.1, base.2);
        for (name, value) in steps {
            color = apply_color_transform(color, name, *value);
        }
        (color.r, color.g, color.b)
    }

    fn assert_close(actual: (u8, u8, u8), expected: (u8, u8, u8)) {
        let close = |a: u8, b: u8| a.abs_diff(b) <= 1;
        assert!(
            close(actual.0, expected.0)
                && close(actual.1, expected.1)
                && close(actual.2, expected.2),
            "{actual:?} is not within one of {expected:?}"
        );
    }

    #[test]
    fn colour_transforms_match_powerpoints_rendering() {
        // Accent 1 of the probe theme. A channel that lands on a half step may
        // round either way against PowerPoint's floating point arithmetic, so the
        // comparisons allow one step.
        let accent = (0x4F, 0x81, 0xBD);
        let black = (0, 0, 0);
        assert_close(transformed(black, &[("tint", 75_000)]), (137, 137, 137));
        assert_close(transformed(black, &[("tint", 25_000)]), (225, 225, 225));
        assert_close(transformed(black, &[("shade", 50_000)]), (0, 0, 0));
        assert_close(transformed(accent, &[("tint", 50_000)]), (194, 205, 225));
        assert_close(transformed(accent, &[("shade", 50_000)]), (56, 93, 138));
        assert_close(transformed(accent, &[("lumMod", 50_000)]), (37, 64, 97));
        assert_close(transformed(accent, &[("lumMod", 130_000)]), (137, 171, 211));
        assert_close(transformed(accent, &[("lumOff", 20_000)]), (153, 182, 217));
        assert_close(
            transformed(accent, &[("lumMod", 50_000), ("lumOff", 25_000)]),
            (74, 126, 187),
        );
        assert_close(
            transformed(accent, &[("lumMod", 50_000), ("lumOff", 50_000)]),
            (167, 192, 222),
        );
        assert_close(transformed(accent, &[("satMod", 400_000)]), (0, 114, 255));
        assert_close(transformed(accent, &[("satMod", 150_000)]), (52, 127, 216));
        assert_close(transformed(accent, &[("satOff", 30_000)]), (43, 126, 225));
        assert_close(
            transformed(accent, &[("tint", 50_000), ("satMod", 200_000)]),
            (178, 200, 241),
        );
    }

    #[test]
    fn hsl_round_trips() {
        for color in [
            Rgba::from_rgb(0x44, 0x72, 0xC4),
            Rgba::BLACK,
            Rgba::WHITE,
            Rgba::from_rgb(0x12, 0x34, 0x56),
        ] {
            let (hue, saturation, luminance) = rgb_to_hsl(color.clone());
            let back = hsl_to_rgb(hue, saturation, luminance, color.a);
            assert_eq!(back, color, "{color:?}");
        }
    }
}
