//! Masters and layouts: what a slide inherits.
//!
//! A slide part carries only what its author changed. Placement, body properties
//! and text styles come from the slide layout, which itself inherits from the
//! slide master, so a real deck's title shape often has an empty `p:spPr` and no
//! run properties at all.
//!
//! This module reads a master or layout into a [`TemplatePart`] and combines the
//! two into a [`SlideTemplate`]: the shapes a slide shows behind its own content,
//! and the placeholder table it can inherit from.
//!
//! Rules, from ECMA-376 Part 1 §19.3:
//!
//! - slide to layout: by `p:ph@idx` when it is non-zero (a type-compatible
//!   placeholder preferred), otherwise by type, with `title` and `ctrTitle`
//!   matching each other;
//! - layout to master: by role, where every content type and `subTitle` map onto
//!   the master's body placeholder;
//! - a placeholder shape in a layout or master contributes its placement and
//!   body properties only: its prompt text ("Click to edit Master title style")
//!   is never drawn.

use ofdbox_folio_ir::{ComposedItem, Size};

use crate::PptxError;
use crate::shape::{ParseCtx, Xfrm, parse_background};
use crate::slide::PageBackground;
use crate::text::{BodyOverlay, TemplateText, TxTemplates};
use crate::xml::{XmlReader, attr, xml_error};

/// How a placeholder maps onto the master's text-style roles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// Title and centre-title placeholders.
    Title,
    /// Body, object and other content placeholders.
    Body,
    /// Date, footer and slide-number placeholders.
    Other,
}

/// The role of a `p:ph@type` value.
pub(crate) fn role_of(kind: &str) -> Role {
    match kind {
        "title" | "ctrTitle" => Role::Title,
        "body" | "obj" | "subTitle" | "pic" | "tbl" | "chart" | "dgm" | "media" | "clipArt"
        | "hdr" => Role::Body,
        _ => Role::Other,
    }
}

/// Whether two placeholder types may inherit from each other.
fn compatible(inherited: &str, wanted: &str) -> bool {
    if inherited == wanted {
        return true;
    }
    if role_of(inherited) == Role::Title && role_of(wanted) == Role::Title {
        return true;
    }
    role_of(inherited) == Role::Body && role_of(wanted) == Role::Body
}

/// Overlay the layout placeholder's `a:bodyPr` declarations over the master's.
fn merge_bodies(base: Option<&BodyOverlay>, top: Option<&BodyOverlay>) -> Option<BodyOverlay> {
    match (base, top) {
        (Some(base), Some(top)) => Some(base.merged_with(top)),
        (Some(base), None) => Some(base.clone()),
        (None, Some(top)) => Some(top.clone()),
        (None, None) => None,
    }
}

/// Put the layout placeholder's list style over the master placeholder's.
fn merge_list_styles(
    top: Option<&TemplateText>,
    base: Option<&TemplateText>,
) -> Option<TemplateText> {
    match (top, base) {
        (Some(top), Some(base)) => Some(base.merged_with(top)),
        (Some(top), None) => Some(top.clone()),
        (None, Some(base)) => Some(base.clone()),
        (None, None) => None,
    }
}

/// A placeholder inherited from a layout or master.
#[derive(Clone, Debug)]
pub(crate) struct PlaceholderTemplate {
    /// `p:ph@type`, `obj` when absent.
    pub kind: String,
    /// `p:ph@idx`, when it is non-zero.
    pub idx: Option<String>,
    /// Text-style role.
    pub role: Role,
    /// Placement, when the placeholder declares one.
    pub xfrm: Option<Xfrm>,
    /// Body properties declared by the placeholder's `a:bodyPr`; prompt text
    /// is dropped.
    pub body: Option<BodyOverlay>,
    /// The placeholder's own `a:lstStyle` levels, which refine the role's text
    /// styles for the slides that use it.
    pub list_style: Option<TemplateText>,
}

/// A parsed master or layout part.
#[derive(Clone, Debug, Default)]
pub(crate) struct TemplatePart {
    /// Shapes the slide shows behind its own content.
    pub items: Vec<ComposedItem>,
    /// Placeholders the slide may inherit from.
    pub placeholders: Vec<PlaceholderTemplate>,
    /// Page background declared by this part.
    pub background: Option<PageBackground>,
    /// The master's text styles; `None` for layouts.
    pub text_styles: Option<TxTemplates>,
    /// The part declares `showMasterSp="0"`: master shapes are hidden.
    pub hide_master_shapes: bool,
}

/// What one slide inherits from its layout and master.
#[derive(Clone, Debug, Default)]
pub(crate) struct SlideTemplate {
    /// Master and layout shapes, in paint order.
    pub items: Vec<ComposedItem>,
    /// How many leading items came from the master.
    pub master_item_count: usize,
    /// Placeholder table.
    pub placeholders: Vec<PlaceholderTemplate>,
    /// Background from the layout, else the master.
    pub background: Option<PageBackground>,
    /// Text styles from the master.
    pub text: TxTemplates,
}

impl SlideTemplate {
    /// Combine a master and one of its layouts.
    pub fn build(master: &TemplatePart, layout: &TemplatePart) -> Self {
        let mut items = if layout.hide_master_shapes {
            Vec::new()
        } else {
            master.items.clone()
        };
        let master_item_count = items.len();
        items.extend(layout.items.iter().cloned());
        let mut placeholders = Vec::with_capacity(layout.placeholders.len());
        for layout_placeholder in &layout.placeholders {
            let inherited = master
                .placeholders
                .iter()
                .find(|candidate| {
                    compatible(&candidate.kind, &layout_placeholder.kind)
                        && candidate.idx == layout_placeholder.idx
                })
                .or_else(|| {
                    master
                        .placeholders
                        .iter()
                        .find(|candidate| compatible(&candidate.kind, &layout_placeholder.kind))
                });
            placeholders.push(PlaceholderTemplate {
                kind: layout_placeholder.kind.clone(),
                idx: layout_placeholder.idx.clone(),
                role: layout_placeholder.role,
                xfrm: layout_placeholder
                    .xfrm
                    .or_else(|| inherited.and_then(|placeholder| placeholder.xfrm)),
                body: merge_bodies(
                    inherited.and_then(|placeholder| placeholder.body.as_ref()),
                    layout_placeholder.body.as_ref(),
                ),
                list_style: merge_list_styles(
                    layout_placeholder.list_style.as_ref(),
                    inherited.and_then(|placeholder| placeholder.list_style.as_ref()),
                ),
            });
        }
        // A master placeholder the layout does not repeat is still a fallback.
        for master_placeholder in &master.placeholders {
            let covered = placeholders.iter().any(|known| {
                compatible(&known.kind, &master_placeholder.kind)
                    && known.idx == master_placeholder.idx
            });
            if !covered {
                placeholders.push(master_placeholder.clone());
            }
        }
        Self {
            items,
            master_item_count,
            placeholders,
            background: layout
                .background
                .clone()
                .or_else(|| master.background.clone()),
            text: master.text_styles.clone().unwrap_or_default(),
        }
    }

    /// Find the placeholder a slide's `p:ph` inherits from.
    ///
    /// `idx` wins when present, preferring a type-compatible placeholder; then
    /// the type is matched.
    pub fn placeholder(&self, kind: &str, idx: Option<&str>) -> Option<&PlaceholderTemplate> {
        if let Some(idx) = idx.filter(|value| !value.is_empty() && *value != "0") {
            if let Some(found) = self.placeholders.iter().find(|placeholder| {
                placeholder.idx.as_deref() == Some(idx) && compatible(&placeholder.kind, kind)
            }) {
                return Some(found);
            }
            if let Some(found) = self
                .placeholders
                .iter()
                .find(|placeholder| placeholder.idx.as_deref() == Some(idx))
            {
                return Some(found);
            }
        }
        self.placeholders
            .iter()
            .find(|placeholder| compatible(&placeholder.kind, kind))
    }

    /// The text properties of a role.
    pub fn text_for(&self, role: Role) -> &TemplateText {
        match role {
            Role::Title => &self.text.title,
            Role::Body => &self.text.body,
            Role::Other => &self.text.other,
        }
    }
}

/// Read a master or layout part.
pub(crate) fn read_part(
    text: &str,
    ctx: &mut ParseCtx,
    resolve_image: crate::slide::ImageResolver<'_>,
    page_size: Size,
) -> Result<TemplatePart, PptxError> {
    let mut reader = XmlReader::from_str(text);
    let mut part = TemplatePart::default();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "sldLayout" | "sldMaster" => {
                    part.hide_master_shapes = matches!(
                        attr(&element, "showMasterSp").as_deref(),
                        Some("0" | "false")
                    );
                }
                "bg" => {
                    part.background = parse_background(&mut reader, ctx, resolve_image, page_size)?;
                }
                "spTree" => {
                    let tree = crate::slide::read_template_tree(&mut reader, ctx, resolve_image)?;
                    part.items = tree.items;
                    part.placeholders = tree.placeholders;
                }
                "txStyles" => {
                    part.text_styles = Some(crate::text::parse_tx_styles(&mut reader, ctx)?);
                }
                // Descend through the part: the shapes live under `p:cSld`.
                _ => {}
            },
            quick_xml::events::Event::Empty(_) => {}
            quick_xml::events::Event::Eof => return Ok(part),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PlaceholderTemplate, Role, SlideTemplate, TemplatePart};
    use crate::text::{BodyOverlay, LevelStyle, ParaOverlay, RunOverlay, TemplateText};
    use ofdbox_folio_ir::{Align, Twips, VerticalAlign};

    fn level(align: Align, size: Option<f64>) -> TemplateText {
        let mut style = LevelStyle {
            paragraph: ParaOverlay {
                align: Some(align),
                ..ParaOverlay::default()
            },
            run: RunOverlay::default(),
            ..LevelStyle::default()
        };
        if let Some(points) = size {
            style.run.size = Some(Twips::from_pt(points));
        }
        TemplateText {
            levels: vec![Some(style)],
        }
    }

    fn placeholder(list_style: Option<TemplateText>) -> PlaceholderTemplate {
        PlaceholderTemplate {
            kind: "body".to_owned(),
            idx: None,
            role: Role::Body,
            xfrm: None,
            body: None,
            list_style,
        }
    }

    #[test]
    fn a_layout_list_style_refines_the_masters_field_by_field() {
        let master = TemplatePart {
            placeholders: vec![placeholder(Some(level(Align::Left, Some(20.0))))],
            ..TemplatePart::default()
        };
        let layout = TemplatePart {
            placeholders: vec![placeholder(Some(level(Align::Center, None)))],
            ..TemplatePart::default()
        };
        let template = SlideTemplate::build(&master, &layout);
        let style = template.placeholders[0]
            .list_style
            .as_ref()
            .expect("list style");
        let merged = style.level(0).expect("level");
        assert_eq!(merged.paragraph.align, Some(Align::Center));
        assert_eq!(merged.run.size, Some(Twips::from_pt(20.0)));
    }

    #[test]
    fn a_layout_body_overlays_only_what_it_declares() {
        let master = TemplatePart {
            placeholders: vec![PlaceholderTemplate {
                body: Some(BodyOverlay {
                    anchor: Some(VerticalAlign::Center),
                    top: Some(4.5),
                    ..BodyOverlay::default()
                }),
                ..placeholder(None)
            }],
            ..TemplatePart::default()
        };
        let layout = TemplatePart {
            placeholders: vec![PlaceholderTemplate {
                body: Some(BodyOverlay {
                    left: Some(7.0),
                    ..BodyOverlay::default()
                }),
                ..placeholder(None)
            }],
            ..TemplatePart::default()
        };
        let template = SlideTemplate::build(&master, &layout);
        let body = template.placeholders[0]
            .body
            .as_ref()
            .expect("inherited body");
        assert_eq!(body.anchor, Some(VerticalAlign::Center));
        assert_eq!(body.top, Some(4.5));
        assert_eq!(body.left, Some(7.0));
    }
}
