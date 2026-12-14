//! quick-xml helpers: local-name matching and attribute access.
//!
//! PresenceML splits its vocabularies across prefixes (`p:`, `a:`, `r:`, `dgm:`),
//! and every element here is matched by local name. Attributes are matched by
//! local name too, except where one element carries two attributes with the same
//! local name from different namespaces — `p:sldId` has both `@id` and `r:id` —
//! which needs [`attr_prefixed`].

use quick_xml::events::BytesStart;
use quick_xml::reader::Reader;

use crate::PptxError;

/// Unified event reader type: reads from `&str`, events borrow the input, no
/// buffer allocation.
pub(crate) type XmlReader<'a> = Reader<&'a [u8]>;

/// Whether an element's local name equals `name`.
pub(crate) fn is_element(element: &BytesStart<'_>, name: &str) -> bool {
    element.local_name().as_ref() == name
}

/// Get an attribute value (matched by local name) with character references
/// resolved.
pub(crate) fn attr(element: &BytesStart<'_>, name: &str) -> Option<String> {
    element.attributes().flatten().find_map(|attribute| {
        if attribute.key.local_name().as_ref() == name {
            attribute
                .normalized_value(quick_xml::XmlVersion::Explicit1_0)
                .ok()
                .map(|value| value.into_owned())
        } else {
            None
        }
    })
}

/// Get an unsigned integer attribute.
pub(crate) fn attr_u64(element: &BytesStart<'_>, name: &str) -> Option<u64> {
    attr(element, name)?.trim().parse().ok()
}

/// Get a floating-point attribute.
pub(crate) fn attr_f64(element: &BytesStart<'_>, name: &str) -> Option<f64> {
    attr(element, name)?.trim().parse().ok()
}

/// Get the value of an attribute that carries a namespace prefix, matching on its
/// local name.
///
/// `p:sldId id="256" r:id="rId2"` has two attributes whose local name is `id`;
/// [`attr`] would return whichever comes first. This picks the prefixed one,
/// which is the relationship id.
pub(crate) fn attr_prefixed(element: &BytesStart<'_>, local: &str) -> Option<String> {
    element.attributes().flatten().find_map(|attribute| {
        if attribute.key.local_name().as_ref() == local && attribute.key.as_ref().contains(':') {
            attribute
                .normalized_value(quick_xml::XmlVersion::Explicit1_0)
                .ok()
                .map(|value| value.into_owned())
        } else {
            None
        }
    })
}

/// Skip a complete element, including its subtree.
///
/// The caller should already have read the element's `Start`; this consumes up to
/// the matching `End`. Used by the slide tree reader for elements this slice does
/// not inspect yet.
#[allow(dead_code)]
pub(crate) fn skip_element(
    reader: &mut XmlReader<'_>,
    start: &BytesStart<'_>,
) -> Result<(), PptxError> {
    let name = start.local_name().as_ref().to_owned();
    let mut depth = 0_usize;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(_) => depth += 1,
            quick_xml::events::Event::End(_) => {
                if depth == 0 {
                    return Ok(());
                }
                depth -= 1;
            }
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(format!(
                    "element {name} has no end tag"
                )));
            }
            _ => {}
        }
    }
}

/// Read the character content of the current element, resolving character
/// references; the caller has consumed the element's start tag.
pub(crate) fn read_text(reader: &mut XmlReader<'_>) -> Result<String, PptxError> {
    let mut text = String::new();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Text(value) => text.push_str(&value),
            quick_xml::events::Event::CData(value) => text.push_str(&value),
            quick_xml::events::Event::GeneralRef(reference) => {
                if let Some(character) = resolve_reference(&reference) {
                    text.push(character);
                }
            }
            quick_xml::events::Event::End(_) => return Ok(text),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(
                    "element text has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    }
}

/// Resolve a character reference of the form `&name;` or `&#123;`; unknown
/// entities return `None`.
pub(crate) fn resolve_reference(raw: &str) -> Option<char> {
    match raw {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let digits = raw.strip_prefix('#')?;
            let code = match digits.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => digits.parse::<u32>().ok()?,
            };
            char::from_u32(code)
        }
    }
}

/// Convert a quick-xml error into a crate error.
pub(crate) fn xml_error(error: quick_xml::Error) -> PptxError {
    PptxError::Xml(error.to_string())
}
