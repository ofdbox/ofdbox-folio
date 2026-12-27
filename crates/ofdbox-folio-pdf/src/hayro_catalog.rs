//! PDF catalog entries parsed through hayro-syntax.
//!
//! The outline tree follows ISO 32000-2, 12.3.3 (document outline) and 12.3.2
//! (destinations); embedded files follow ISO 32000-2, 7.7.4 (name trees) and
//! 7.11.4 (file specifications).

use std::collections::{BTreeMap, HashMap, HashSet};

use hayro_syntax::Pdf;
use hayro_syntax::object::{
    Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, Stream, String as PdfString,
};
use ofdbox_folio_ir::{
    AcroFormInfo, AnnotationAction, AnnotationActionValue, AnnotationInfo, AttachmentId,
    AttachmentInfo, ColorSource, DateTime, Destination, DssVriInfo, FieldMdpInfo, FormFieldInfo,
    FormFieldWidgetInfo, LinkTarget, OptionalContentConfigurationInfo, OptionalContentGroupInfo,
    OptionalContentProperties, OptionalContentUsageInfo, OptionalContentUsageValue, OutlineItem,
    OutputIntentInfo, Point, Rect, Rgba, SignatureInfo,
};

use crate::decode_pdf_string;

/// Maximum number of levels walked in an outline, page or name tree.
const MAX_DEPTH: usize = 64;
/// Maximum number of outline entries or name tree entries read.
const MAX_ENTRIES: usize = 10_000;
/// Maximum nesting depth for values inside `/CreatorInfo`.
const MAX_USAGE_DEPTH: usize = 16;
const PT_TO_MM: f64 = 25.4 / 72.0;

/// Catalog-level data attached to a hayro document source.
pub(crate) struct CatalogData {
    pub(crate) outline: Vec<OutlineItem>,
    pub(crate) attachments: Vec<AttachmentInfo>,
    pub(crate) attachment_streams: Vec<(AttachmentId, ObjectIdentifier)>,
    /// Optional content groups hidden by the default configuration (`/OFF`).
    pub(crate) hidden_ocgs: HashSet<ObjectIdentifier>,
    /// AcroForm field metadata.
    pub(crate) form_fields: Vec<FormFieldInfo>,
    /// Digital signature metadata.
    pub(crate) signatures: Vec<SignatureInfo>,
    /// Optional content group metadata.
    pub(crate) optional_content_groups: Vec<OptionalContentGroupInfo>,
    /// Alternate optional content configurations.
    pub(crate) optional_content_configurations: Vec<OptionalContentConfigurationInfo>,
    /// Default optional content configuration properties (`/OCProperties /D`).
    pub(crate) optional_content_properties: OptionalContentProperties,
    /// Hidden OCG object ids for each named alternate configuration.
    pub(crate) ocg_config_hidden: HashMap<String, HashSet<ObjectIdentifier>>,
    /// Metadata for page annotations.
    pub(crate) annotations: Vec<AnnotationInfo>,
    /// AcroForm document-level flags.
    pub(crate) acroform: AcroFormInfo,
    /// Raw DER bytes of `/DSS /Certs` streams.
    pub(crate) dss_certificate_ders: Vec<Vec<u8>>,
    /// Raw DER bytes of `/DSS /CRLs` streams.
    pub(crate) dss_crl_ders: Vec<Vec<u8>>,
    /// Raw DER bytes of `/DSS /OCSPs` streams.
    pub(crate) dss_ocsp_ders: Vec<Vec<u8>>,
    /// Optional content group object ids keyed by display name.
    pub(crate) ocg_ids: HashMap<String, ObjectIdentifier>,
    /// Document language (`/Lang`).
    pub(crate) language: Option<String>,
    /// PDF output intents, in catalog order.
    pub(crate) output_intents: Vec<OutputIntentInfo>,
    /// Decoded XMP metadata packet (`/Metadata`), when present.
    pub(crate) xmp_metadata: Option<Vec<u8>>,
    /// Field names keyed by object id, used to resolve `/CO`.
    field_names: HashMap<ObjectIdentifier, String>,
}

impl CatalogData {
    fn empty() -> Self {
        Self {
            outline: Vec::new(),
            attachments: Vec::new(),
            attachment_streams: Vec::new(),
            hidden_ocgs: HashSet::new(),
            form_fields: Vec::new(),
            signatures: Vec::new(),
            optional_content_groups: Vec::new(),
            optional_content_configurations: Vec::new(),
            optional_content_properties: OptionalContentProperties::default(),
            ocg_config_hidden: HashMap::new(),
            annotations: Vec::new(),
            acroform: AcroFormInfo::default(),
            dss_certificate_ders: Vec::new(),
            dss_crl_ders: Vec::new(),
            dss_ocsp_ders: Vec::new(),
            ocg_ids: HashMap::new(),
            language: None,
            output_intents: Vec::new(),
            xmp_metadata: None,
            field_names: HashMap::new(),
        }
    }
}

fn flatten_ocg_order(
    array: &Array<'_>,
    names: &HashMap<ObjectIdentifier, String>,
    out: &mut Vec<String>,
    depth: usize,
) {
    if depth > 16 {
        return;
    }
    for entry in array.iter::<Object<'_>>() {
        match entry {
            Object::Array(nested) => flatten_ocg_order(&nested, names, out, depth + 1),
            Object::Dict(group) => {
                let name = group
                    .obj_id()
                    .and_then(|id| names.get(&id))
                    .cloned()
                    .or_else(|| {
                        group
                            .get::<Object<'_>>(b"Name")
                            .and_then(|object| pdf_object_text(&object))
                    });
                if let Some(name) = name {
                    out.push(name);
                }
            }
            _ => {}
        }
    }
}

fn ocg_name_for(group: &Dict<'_>, names: &HashMap<ObjectIdentifier, String>) -> Option<String> {
    group
        .obj_id()
        .and_then(|id| names.get(&id))
        .cloned()
        .or_else(|| {
            group
                .get::<Object<'_>>(b"Name")
                .and_then(|object| pdf_object_text(&object))
        })
}

fn ocg_rbgroups(
    configuration: &Dict<'_>,
    names: &HashMap<ObjectIdentifier, String>,
) -> Vec<Vec<String>> {
    let Some(groups) = configuration.get::<Array<'_>>(b"RBGroups") else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for entry in groups.iter::<Object<'_>>() {
        let Object::Array(group) = entry else {
            continue;
        };
        let mut members = Vec::new();
        for entry in group.iter::<Object<'_>>() {
            if let Object::Dict(member) = entry
                && let Some(name) = ocg_name_for(&member, names)
            {
                members.push(name);
            }
        }
        if members.len() >= 2 {
            result.push(members);
        }
    }
    result
}

fn ocg_list_mode(configuration: &Dict<'_>) -> Option<String> {
    configuration
        .get::<Name<'_>>(b"ListMode")
        .map(|mode| String::from_utf8_lossy(mode.as_ref()).into_owned())
        .filter(|mode| !mode.is_empty())
}

fn ocg_intents(group: &Dict<'_>) -> Vec<String> {
    let Some(intent) = group.get::<Object<'_>>(b"Intent") else {
        return Vec::new();
    };
    let mut intents = Vec::new();
    match intent {
        Object::Name(name) => intents.push(String::from_utf8_lossy(&name).into_owned()),
        Object::Array(array) => {
            for value in array.iter::<Object<'_>>() {
                if let Object::Name(name) = value {
                    intents.push(String::from_utf8_lossy(&name).into_owned());
                }
            }
        }
        _ => {}
    }
    intents.retain(|intent| !intent.is_empty());
    intents
}

fn usage_text(dict: &Dict<'_>, key: &[u8]) -> Option<String> {
    dict.get::<Object<'_>>(key)
        .and_then(|object| pdf_object_text(&object))
        .filter(|value| !value.is_empty())
}

fn usage_value(object: &Object<'_>, depth: usize) -> Option<OptionalContentUsageValue> {
    if depth == 0 {
        return None;
    }
    match object {
        Object::Null(_) => Some(OptionalContentUsageValue::Null),
        Object::String(_) => pdf_object_text(object).map(OptionalContentUsageValue::Text),
        Object::Name(name) => Some(OptionalContentUsageValue::Name(
            String::from_utf8_lossy(name).into_owned(),
        )),
        Object::Number(number) => Some(OptionalContentUsageValue::Number(
            number.as_f64().to_string(),
        )),
        Object::Boolean(value) => Some(OptionalContentUsageValue::Boolean(*value)),
        Object::Array(array) => Some(OptionalContentUsageValue::Array(
            array
                .iter::<Object<'_>>()
                .filter_map(|object| usage_value(&object, depth - 1))
                .collect(),
        )),
        Object::Dict(dict) => Some(OptionalContentUsageValue::Dictionary(
            dict.keys()
                .filter_map(|key| {
                    let value = dict.get::<Object<'_>>(key.as_ref())?;
                    Some((
                        String::from_utf8_lossy(key.as_ref()).into_owned(),
                        usage_value(&value, depth - 1)?,
                    ))
                })
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .collect(),
        )),
        _ => None,
    }
}

fn ocg_usage(group: &Dict<'_>) -> OptionalContentUsageInfo {
    let Some(usage) = group.get::<Dict<'_>>(b"Usage") else {
        return OptionalContentUsageInfo::default();
    };
    let mut info = OptionalContentUsageInfo::default();
    if let Some(creator) = usage.get::<Dict<'_>>(b"CreatorInfo") {
        info.creator = usage_text(&creator, b"Creator");
        info.creator_subtype = usage_text(&creator, b"Subtype");
        for key in creator.keys() {
            let key_text = String::from_utf8_lossy(key.as_ref()).into_owned();
            if key_text == "Creator" || key_text == "Subtype" {
                continue;
            }
            if let Some(value) = creator
                .get::<Object<'_>>(key.as_ref())
                .and_then(|object| usage_value(&object, MAX_USAGE_DEPTH))
            {
                info.creator_extra.push((key_text, value));
            }
        }
        info.creator_extra
            .sort_by(|left, right| left.0.cmp(&right.0));
    }
    if let Some(zoom) = usage.get::<Dict<'_>>(b"Zoom") {
        info.zoom_min = zoom
            .get::<Object<'_>>(b"min")
            .and_then(|object| number_of_object(&object));
        info.zoom_max = zoom
            .get::<Object<'_>>(b"max")
            .and_then(|object| number_of_object(&object));
    }
    if let Some(language) = usage.get::<Dict<'_>>(b"Language") {
        info.language = usage_text(&language, b"Lang");
        info.language_preferred = usage_text(&language, b"Preferred");
    }
    if let Some(export) = usage.get::<Dict<'_>>(b"Export") {
        info.export_state = usage_text(&export, b"ExportState");
    }
    if let Some(print) = usage.get::<Dict<'_>>(b"Print") {
        info.print_subtype = usage_text(&print, b"Subtype");
        info.print_state = usage_text(&print, b"PrintState");
    }
    if let Some(view) = usage.get::<Dict<'_>>(b"View") {
        info.view_state = usage_text(&view, b"ViewState");
    }
    if let Some(user) = usage.get::<Dict<'_>>(b"User") {
        info.user_type = usage_text(&user, b"Type");
        match user.get::<Object<'_>>(b"Name") {
            Some(Object::Array(names)) => {
                info.user_names = names
                    .iter::<Object<'_>>()
                    .filter_map(|name| pdf_object_text(&name))
                    .filter(|name| !name.is_empty())
                    .collect();
            }
            Some(name) => {
                if let Some(name) = pdf_object_text(&name).filter(|name| !name.is_empty()) {
                    info.user_names.push(name);
                }
            }
            None => {}
        }
    }
    if let Some(page_element) = usage.get::<Dict<'_>>(b"PageElement") {
        info.page_element = usage_text(&page_element, b"Subtype");
    }
    info
}

fn output_intent_info(intent: &Dict<'_>) -> Option<OutputIntentInfo> {
    let text = |key: &[u8]| {
        intent
            .get::<Object<'_>>(key)
            .and_then(|object| pdf_object_text(&object))
    };
    Some(OutputIntentInfo {
        subtype: intent
            .get::<Name<'_>>(b"S")
            .map(|name| String::from_utf8_lossy(name.as_ref()).into_owned()),
        output_condition_identifier: text(b"OutputConditionIdentifier"),
        output_condition: text(b"OutputCondition"),
        registry_name: text(b"RegistryName"),
        info: text(b"Info"),
        profile: intent
            .get::<Stream<'_>>(b"DestOutputProfile")
            .and_then(|stream| stream.decoded_data().ok())
            .map(|data| data.into_owned()),
    })
}

pub(crate) fn read(pdf: &Pdf) -> CatalogData {
    let Some(catalog) = root_catalog(pdf) else {
        return CatalogData::empty();
    };
    let mut data = CatalogData::empty();
    data.language = catalog
        .get::<Object<'_>>(b"Lang")
        .and_then(|object| pdf_object_text(&object));
    data.output_intents = catalog
        .get::<Array<'_>>(b"OutputIntents")
        .map(|intents| {
            intents
                .iter::<Dict<'_>>()
                .filter_map(|intent| output_intent_info(&intent))
                .collect()
        })
        .unwrap_or_default();
    data.xmp_metadata = catalog
        .get::<Stream<'_>>(b"Metadata")
        .and_then(|stream| stream.decoded_data().ok())
        .map(|data| data.into_owned());
    if let Some(properties) = catalog.get::<Dict>(b"OCProperties") {
        let mut all: Vec<(ObjectIdentifier, String)> = Vec::new();
        let mut all_ids = HashSet::new();
        let mut intents = HashMap::new();
        let mut usages = HashMap::new();
        if let Some(groups) = properties.get::<Array>(b"OCGs") {
            for group in groups.iter::<Dict<'_>>() {
                if let Some(id) = group.obj_id()
                    && all_ids.insert(id)
                {
                    let name = group
                        .get::<Object<'_>>(b"Name")
                        .and_then(|object| pdf_object_text(&object))
                        .unwrap_or_default();
                    intents.insert(id, ocg_intents(&group));
                    usages.insert(id, ocg_usage(&group));
                    all.push((id, name));
                }
            }
        }
        let all_id_list: Vec<ObjectIdentifier> = all.iter().map(|(id, _)| *id).collect();
        let mut hidden = HashSet::new();
        if let Some(default) = properties.get::<Dict>(b"D") {
            let ids = |key: &[u8]| -> HashSet<ObjectIdentifier> {
                default
                    .get::<Array>(key)
                    .map(|array| {
                        array
                            .iter::<Dict<'_>>()
                            .filter_map(|group| group.obj_id())
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let visible = ids(b"ON");
            let off = ids(b"OFF");
            let base_off = default
                .get::<Name<'_>>(b"BaseState")
                .is_some_and(|state| state.as_ref() == b"OFF");
            if all_id_list.is_empty() {
                hidden.extend(off);
            } else {
                for id in &all_id_list {
                    if visible.contains(id) {
                        continue;
                    }
                    if off.contains(id) || base_off {
                        hidden.insert(*id);
                    }
                }
            }
        }
        data.ocg_ids = all
            .iter()
            .filter(|(_, name)| !name.is_empty())
            .map(|(id, name)| (name.clone(), *id))
            .collect();
        let names: HashMap<ObjectIdentifier, String> =
            all.iter().map(|(id, name)| (*id, name.clone())).collect();
        if let Some(default) = properties.get::<Dict>(b"D") {
            data.optional_content_properties = OptionalContentProperties {
                rbgroups: ocg_rbgroups(&default, &names),
                list_mode: ocg_list_mode(&default),
            };
        }
        let locked = properties
            .get::<Dict<'_>>(b"D")
            .and_then(|default| default.get::<Array<'_>>(b"Locked"))
            .or_else(|| properties.get::<Array<'_>>(b"Locked"));
        let locked_ids: HashSet<ObjectIdentifier> = locked
            .map(|array| {
                array
                    .iter::<Dict<'_>>()
                    .filter_map(|group| group.obj_id())
                    .collect()
            })
            .unwrap_or_default();
        data.optional_content_groups = all
            .into_iter()
            .map(|(id, name)| OptionalContentGroupInfo {
                name,
                visible: !hidden.contains(&id),
                locked: locked_ids.contains(&id),
                intents: intents.remove(&id).unwrap_or_default(),
                usage: usages.remove(&id).unwrap_or_default(),
            })
            .collect();
        if let Some(configurations) = properties.get::<Array>(b"Configs") {
            for configuration in configurations.iter::<Dict<'_>>() {
                let group_names = |key: &[u8]| -> Vec<String> {
                    configuration
                        .get::<Array>(key)
                        .map(|array| {
                            array
                                .iter::<Dict<'_>>()
                                .filter_map(|group| group.obj_id())
                                .filter_map(|id| names.get(&id).cloned())
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let on = configuration
                    .get::<Array>(b"ON")
                    .map(|array| {
                        array
                            .iter::<Dict<'_>>()
                            .filter_map(|group| group.obj_id())
                            .collect::<HashSet<_>>()
                    })
                    .unwrap_or_default();
                let off = configuration
                    .get::<Array>(b"OFF")
                    .map(|array| {
                        array
                            .iter::<Dict<'_>>()
                            .filter_map(|group| group.obj_id())
                            .collect::<HashSet<_>>()
                    })
                    .unwrap_or_default();
                let base_off = configuration
                    .get::<Name<'_>>(b"BaseState")
                    .is_some_and(|state| state.as_ref() == b"OFF");
                let mut configuration_hidden = HashSet::new();
                if all_id_list.is_empty() {
                    configuration_hidden.extend(off);
                } else {
                    for id in &all_id_list {
                        if on.contains(id) {
                            continue;
                        }
                        if off.contains(id) || base_off {
                            configuration_hidden.insert(*id);
                        }
                    }
                }
                let name = configuration
                    .get::<Object<'_>>(b"Name")
                    .and_then(|object| pdf_object_text(&object));
                if let Some(name) = &name {
                    data.ocg_config_hidden
                        .insert(name.clone(), configuration_hidden);
                }
                let mut order = Vec::new();
                if let Some(order_array) = configuration.get::<Array<'_>>(b"Order") {
                    flatten_ocg_order(&order_array, &names, &mut order, 0);
                }
                data.optional_content_configurations
                    .push(OptionalContentConfigurationInfo {
                        name,
                        base_state: configuration
                            .get::<Name<'_>>(b"BaseState")
                            .map(|state| String::from_utf8_lossy(state.as_ref()).into_owned()),
                        on: group_names(b"ON"),
                        off: group_names(b"OFF"),
                        order,
                        locked: group_names(b"Locked"),
                        rbgroups: ocg_rbgroups(&configuration, &names),
                        list_mode: ocg_list_mode(&configuration),
                    });
            }
        }
        data.hidden_ocgs = hidden;
    }
    if let Some(outlines) = catalog.get::<Dict>(b"Outlines")
        && let Some(first) = outlines.get::<Dict>(b"First")
    {
        let destinations = named_destinations(&catalog);
        let page_indices = page_indices(pdf);
        let mut walker = OutlineWalker {
            pdf,
            page_indices,
            destinations,
            seen: HashSet::new(),
            count: 0,
        };
        data.outline = walker.siblings(&first, 0);
    }
    if let Some(embedded_files) = catalog
        .get::<Dict>(b"Names")
        .and_then(|names| names.get::<Dict>(b"EmbeddedFiles"))
    {
        let mut files = Vec::new();
        let mut seen = HashSet::new();
        let mut count = 0;
        walk_name_tree(
            &embedded_files,
            0,
            &mut seen,
            &mut count,
            &mut |key, value| {
                if let Some(file) = embedded_file(pdf, key, value) {
                    files.push(file);
                }
            },
        );
        data.attachments.reserve(files.len());
        data.attachment_streams.reserve(files.len());
        for (index, file) in files.into_iter().enumerate() {
            let id = AttachmentId::new(index as u64 + 1);
            data.attachments.push(AttachmentInfo {
                id,
                name: file.name,
                format: file.format,
                size: file.size,
                created: file.created,
            });
            data.attachment_streams.push((id, file.stream));
        }
    }
    let (widgets, annotations_info) = page_annotations(pdf);
    data.annotations = annotations_info;
    let mut dss_certificates = 0;
    let mut dss_crls = 0;
    let mut dss_ocsps = 0;
    let mut vri_keys = Vec::new();
    let mut dss_vri_entries = Vec::new();
    let mut dss_certificate_ders = Vec::new();
    let mut dss_crl_ders = Vec::new();
    let mut dss_ocsp_ders = Vec::new();
    if let Some(dss) = catalog.get::<Dict<'_>>(b"DSS") {
        if let Some(certs) = dss.get::<Array<'_>>(b"Certs") {
            for stream in certs.iter::<Stream<'_>>() {
                dss_certificates += 1;
                if let Ok(data) = stream.decoded_data() {
                    dss_certificate_ders.push(data.into_owned());
                }
            }
        }
        if let Some(crls) = dss.get::<Array<'_>>(b"CRLs") {
            for stream in crls.iter::<Stream<'_>>() {
                dss_crls += 1;
                if let Ok(data) = stream.decoded_data() {
                    dss_crl_ders.push(data.into_owned());
                }
            }
        }
        if let Some(ocsps) = dss.get::<Array<'_>>(b"OCSPs") {
            for stream in ocsps.iter::<Stream<'_>>() {
                dss_ocsps += 1;
                if let Ok(data) = stream.decoded_data() {
                    dss_ocsp_ders.push(data.into_owned());
                }
            }
        }
        if let Some(vri) = dss.get::<Dict<'_>>(b"VRI") {
            let mut entries = Vec::new();
            for name in vri.keys() {
                let key = String::from_utf8_lossy(name.as_ref()).into_owned();
                let entry = vri.get::<Dict<'_>>(name.as_ref());
                let timestamp = entry.as_ref().and_then(|entry| {
                    entry
                        .get::<Object<'_>>(b"TU")
                        .and_then(|object| match object {
                            Object::String(string) => Some(decode_pdf_string(string.as_bytes())),
                            _ => None,
                        })
                        .filter(|value| !value.is_empty())
                });
                entries.push(DssVriInfo {
                    key,
                    timestamp,
                    certificate_ranges: entry
                        .as_ref()
                        .map(|entry| vri_ranges(entry, b"Cert"))
                        .unwrap_or_default(),
                    crl_ranges: entry
                        .as_ref()
                        .map(|entry| vri_ranges(entry, b"CRL"))
                        .unwrap_or_default(),
                    ocsp_ranges: entry
                        .as_ref()
                        .map(|entry| vri_ranges(entry, b"OCSP"))
                        .unwrap_or_default(),
                });
            }
            entries.sort_by(|left, right| left.key.cmp(&right.key));
            vri_keys = entries.iter().map(|entry| entry.key.clone()).collect();
            dss_vri_entries = entries;
        }
    }
    data.dss_certificate_ders = dss_certificate_ders;
    data.dss_crl_ders = dss_crl_ders;
    data.dss_ocsp_ders = dss_ocsp_ders;
    if let Some(form) = catalog.get::<Dict<'_>>(b"AcroForm") {
        data.acroform = AcroFormInfo {
            need_appearances: form
                .get::<Object<'_>>(b"NeedAppearances")
                .is_some_and(|flag| matches!(flag, Object::Boolean(true))),
            signature_flags: form
                .get::<Object<'_>>(b"SigFlags")
                .and_then(|object| number_of_object(&object))
                .map(|value| value as i64)
                .unwrap_or(0),
            has_xfa: form.get::<Object<'_>>(b"XFA").is_some(),
            calculation_order: Vec::new(),
            dss_certificates,
            dss_crls,
            dss_ocsps,
            vri_keys,
            dss_vri_entries,
            dss_certificate_details: Vec::new(),
        };
        if let Some(fields) = form.get::<Array<'_>>(b"Fields") {
            let mut seen = HashSet::new();
            let mut count = 0;
            for field in fields.iter::<Dict<'_>>() {
                read_form_field(
                    &field, "", None, 0, None, None, None, None, None, None, None, None, &widgets,
                    &mut data, &mut seen, &mut count, 0,
                );
            }
        }
        if let Some(order) = form.get::<Array<'_>>(b"CO") {
            for field in order.iter::<Dict<'_>>() {
                if let Some(name) = field
                    .obj_id()
                    .and_then(|id| data.field_names.get(&id))
                    .cloned()
                {
                    data.acroform.calculation_order.push(name);
                }
            }
        }
    }
    let file_length = pdf.data().as_ref().len() as i64;
    for signature in &mut data.signatures {
        signature.covers_whole_file = byte_range_covers_file(signature.byte_range, file_length);
    }
    data
}

fn byte_range_covers_file(byte_range: Option<[i64; 4]>, file_length: i64) -> bool {
    let Some([a, b, c, d]) = byte_range else {
        return false;
    };
    a == 0 && b >= 0 && c >= a + b && d >= 0 && c + d == file_length
}

fn parse_pdf_date(text: &str) -> Option<DateTime> {
    let text = text.trim();
    let digits = text.strip_prefix("D:").unwrap_or(text);
    let bytes = digits.as_bytes();
    let number = |start: usize, length: usize, default: u32| -> Option<u32> {
        if start >= bytes.len() {
            return Some(default);
        }
        if start + length > bytes.len() {
            return None;
        }
        let mut value = 0_u32;
        for &byte in &bytes[start..start + length] {
            if !byte.is_ascii_digit() {
                return None;
            }
            value = value * 10 + u32::from(byte - b'0');
        }
        Some(value)
    };
    let year = number(0, 4, 0)?;
    let month = number(4, 2, 1)?;
    let day = number(6, 2, 1)?;
    let hour = number(8, 2, 0)?;
    let minute = number(10, 2, 0)?;
    let second = number(12, 2, 0)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut utc_offset_minutes = 0_i16;
    if let Some(&sign) = bytes.get(14)
        && (sign == b'+' || sign == b'-')
    {
        let timezone: Vec<u8> = bytes[15..]
            .iter()
            .copied()
            .filter(u8::is_ascii_digit)
            .take(4)
            .collect();
        if timezone.len() < 2 {
            return None;
        }
        let hours = u32::from(timezone[0] - b'0') * 10 + u32::from(timezone[1] - b'0');
        let minutes = if timezone.len() >= 4 {
            u32::from(timezone[2] - b'0') * 10 + u32::from(timezone[3] - b'0')
        } else {
            0
        };
        if hours > 23 || minutes > 59 {
            return None;
        }
        let offset = (hours as i16) * 60 + minutes as i16;
        utc_offset_minutes = if sign == b'-' { -offset } else { offset };
    }
    Some(DateTime {
        year: year as i32,
        month: month as u8,
        day: day as u8,
        hour: hour as u8,
        minute: minute as u8,
        second: second as u8,
        utc_offset_minutes,
    })
}

pub(crate) fn pdf_object_text(object: &Object<'_>) -> Option<String> {
    match object {
        Object::String(string) => Some(decode_pdf_string(string.as_bytes())),
        Object::Name(name) => Some(String::from_utf8_lossy(name.as_ref()).into_owned()),
        Object::Boolean(value) => Some(if *value { "true" } else { "false" }.to_owned()),
        Object::Number(number) => Some(number.as_f64().to_string()),
        _ => None,
    }
}

fn signature_info(signature: &Dict<'_>, field_name: &str) -> SignatureInfo {
    let byte_range = signature
        .get::<Array<'_>>(b"ByteRange")
        .map(|array| {
            array
                .iter::<Object<'_>>()
                .filter_map(|object| match object {
                    Object::Number(number) => Some(number.as_f64() as i64),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .filter(|values| values.len() >= 4)
        .map(|values| [values[0], values[1], values[2], values[3]]);
    let contents: Vec<u8> = signature
        .get::<Object<'_>>(b"Contents")
        .and_then(|object| match object {
            Object::String(string) => Some(string.as_bytes().to_vec()),
            _ => None,
        })
        .unwrap_or_default();
    let contents_bytes = contents.len();
    let mut doc_mdp_permission = None;
    let mut field_mdp = None;
    if let Some(references) = signature.get::<Array<'_>>(b"Reference") {
        for reference in references.iter::<Dict<'_>>() {
            let Some(method) = reference
                .get::<Name<'_>>(b"TransformMethod")
                .map(|name| name.as_ref().to_vec())
            else {
                continue;
            };
            let Some(params) = reference.get::<Dict<'_>>(b"TransformParams") else {
                continue;
            };
            match method.as_slice() {
                b"DocMDP" => {
                    if doc_mdp_permission.is_none() {
                        doc_mdp_permission = params
                            .get::<Object<'_>>(b"P")
                            .and_then(|object| number_of_object(&object))
                            .map(|value| value as i64);
                    }
                }
                b"FieldMDP" => {
                    field_mdp = Some(FieldMdpInfo {
                        action: params
                            .get::<Object<'_>>(b"Action")
                            .and_then(|object| pdf_object_text(&object)),
                        fields: params
                            .get::<Array<'_>>(b"Fields")
                            .map(|array| {
                                array
                                    .iter::<Object<'_>>()
                                    .filter_map(|object| pdf_object_text(&object))
                                    .collect()
                            })
                            .unwrap_or_default(),
                    });
                }
                _ => {}
            }
        }
    }
    let signed_at = signature
        .get::<Object<'_>>(b"M")
        .and_then(|object| pdf_object_text(&object));
    let signed_at_datetime = signed_at.as_deref().and_then(parse_pdf_date);
    SignatureInfo {
        name: signature
            .get::<Object<'_>>(b"Name")
            .and_then(|object| pdf_object_text(&object))
            .or_else(|| (!field_name.is_empty()).then(|| field_name.to_owned())),
        filter: signature
            .get::<Object<'_>>(b"Filter")
            .and_then(|object| pdf_object_text(&object)),
        sub_filter: signature
            .get::<Object<'_>>(b"SubFilter")
            .and_then(|object| pdf_object_text(&object)),
        signed_at,
        signed_at_datetime,
        byte_range,
        contents_bytes,
        contents,
        digest_matches: None,
        signer_common_name: None,
        signer_issuer_common_name: None,
        signer_serial_number: None,
        signer_not_before: None,
        signer_not_after: None,
        signer_signature_algorithm: None,
        signer_public_key_algorithm: None,
        cms_signing_time: None,
        cms_signature_algorithm: None,
        cms_signature_valid: None,
        signer_chain_valid: None,
        signer_chain_subjects: Vec::new(),
        signer_crl_valid: None,
        signer_ocsp_valid: None,
        reason: signature
            .get::<Object<'_>>(b"Reason")
            .and_then(|object| pdf_object_text(&object)),
        location: signature
            .get::<Object<'_>>(b"Location")
            .and_then(|object| pdf_object_text(&object)),
        contact_info: signature
            .get::<Object<'_>>(b"ContactInfo")
            .and_then(|object| pdf_object_text(&object)),
        covers_whole_file: false,
        doc_mdp_permission,
        field_mdp,
        attributes: Vec::new(),
    }
}

fn page_annotations(
    pdf: &Pdf,
) -> (
    HashMap<ObjectIdentifier, FormFieldWidgetInfo>,
    Vec<AnnotationInfo>,
) {
    let mut widgets = HashMap::new();
    let mut annotations_info = Vec::new();
    let pages = pdf.pages();
    for index in 0..pages.len() {
        let Some(page) = pages.get(index) else {
            continue;
        };
        let Some(annotations) = page.raw().get::<Array<'_>>(b"Annots") else {
            continue;
        };
        for annotation in annotations.iter::<Dict<'_>>() {
            let Some(rect) = annotation_rect(&annotation) else {
                continue;
            };
            let subtype = annotation
                .get::<Name<'_>>(b"Subtype")
                .map(|name| String::from_utf8_lossy(name.as_ref()).into_owned())
                .unwrap_or_default();
            let appearance_state = annotation
                .get::<Object<'_>>(b"AS")
                .and_then(|object| pdf_object_text(&object));
            let color = annotation
                .get::<Array<'_>>(b"C")
                .and_then(|array| annotation_color(&array));
            let opacity = annotation
                .get::<Object<'_>>(b"CA")
                .and_then(|object| number_of_object(&object))
                .map(|value| value.clamp(0.0, 1.0) as f32);
            let border = annotation
                .get::<Array<'_>>(b"Border")
                .map(|array| array.iter::<Object<'_>>().collect::<Vec<_>>());
            // Standard Border arrays are [h v w dashArray]; older fixtures
            // and some producers use [w dashArray].
            let border_width = border.as_ref().and_then(|values| {
                if values.len() >= 3 {
                    values.get(2)
                } else {
                    values.first()
                }
                .and_then(number_of_object)
            });
            let border_dash = border
                .as_ref()
                .and_then(|values| {
                    if values.len() >= 4 {
                        values.get(3)
                    } else if values.len() == 2 {
                        values.get(1)
                    } else {
                        None
                    }
                })
                .map(|object| match object {
                    Object::Array(values) => values
                        .iter::<Object<'_>>()
                        .filter_map(|object| number_of_object(&object))
                        .collect(),
                    _ => Vec::new(),
                })
                .unwrap_or_default();
            annotations_info.push(AnnotationInfo {
                page: Some(index),
                subtype: subtype.clone(),
                rect,
                contents: annotation
                    .get::<Object<'_>>(b"Contents")
                    .and_then(|object| pdf_object_text(&object)),
                author: annotation
                    .get::<Object<'_>>(b"T")
                    .and_then(|object| pdf_object_text(&object)),
                name: annotation
                    .get::<Object<'_>>(b"NM")
                    .and_then(|object| pdf_object_text(&object)),
                appearance_state: appearance_state.clone(),
                flags: annotation
                    .get::<Object<'_>>(b"F")
                    .and_then(|object| number_of_object(&object))
                    .map(|value| value as i64)
                    .unwrap_or(0),
                has_appearance: annotation
                    .get::<Dict<'_>>(b"AP")
                    .is_some_and(|appearance| appearance.get::<Object<'_>>(b"N").is_some()),
                color,
                opacity,
                modified_at: annotation
                    .get::<Object<'_>>(b"M")
                    .and_then(|object| pdf_object_text(&object))
                    .as_deref()
                    .and_then(parse_pdf_date),
                border_width,
                border_dash,
                additional_actions: additional_action_keys(&annotation),
                actions: annotation_actions(pdf, &annotation),
                parameters: annotation_parameters(&annotation),
            });
            if subtype == "Widget"
                && let Some(id) = annotation.obj_id()
            {
                let rotation = annotation
                    .get::<Dict<'_>>(b"MK")
                    .and_then(|appearance| appearance.get::<Object<'_>>(b"R"))
                    .and_then(|object| number_of_object(&object))
                    .map(|value| value as i64)
                    .unwrap_or(0);
                let (background_color, border_color, caption, icon) = annotation
                    .get::<Dict<'_>>(b"MK")
                    .map(|appearance| {
                        let caption = appearance
                            .get::<Object<'_>>(b"CA")
                            .and_then(|object| match object {
                                Object::String(string) => {
                                    Some(decode_pdf_string(string.as_bytes()))
                                }
                                _ => None,
                            })
                            .filter(|value| !value.is_empty());
                        let icon =
                            appearance
                                .get::<Object<'_>>(b"I")
                                .and_then(|object| match object {
                                    Object::Name(name) => {
                                        Some(String::from_utf8_lossy(name.as_ref()).into_owned())
                                    }
                                    _ => None,
                                });
                        (
                            appearance
                                .get::<Array<'_>>(b"BG")
                                .and_then(|array| annotation_color(&array)),
                            appearance
                                .get::<Array<'_>>(b"BC")
                                .and_then(|array| annotation_color(&array)),
                            caption,
                            icon,
                        )
                    })
                    .unwrap_or((None, None, None, None));
                let flags = annotation
                    .get::<Object<'_>>(b"F")
                    .and_then(|object| number_of_object(&object))
                    .map(|value| value as i64);
                widgets.insert(
                    id,
                    FormFieldWidgetInfo {
                        page: Some(index),
                        rect,
                        appearance_state,
                        rotation,
                        background_color,
                        border_color,
                        caption,
                        icon,
                        flags,
                    },
                );
            }
        }
    }
    (widgets, annotations_info)
}

fn vri_ranges(dict: &Dict<'_>, key: &[u8]) -> Vec<(usize, usize)> {
    let Some(array) = dict.get::<Array<'_>>(key) else {
        return Vec::new();
    };
    let values: Vec<usize> = array
        .iter::<Object<'_>>()
        .filter_map(|object| number_of_object(&object))
        .filter(|value| *value >= 0.0)
        .map(|value| value as usize)
        .collect();
    values
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| (pair[0], pair[1]))
        .collect()
}

fn additional_action_keys(dict: &Dict<'_>) -> Vec<String> {
    let Some(actions) = dict.get::<Dict<'_>>(b"AA") else {
        return Vec::new();
    };
    let mut keys: Vec<String> = actions
        .keys()
        .map(|name| String::from_utf8_lossy(name.as_ref()).into_owned())
        .collect();
    keys.sort();
    keys
}

fn annotation_actions(pdf: &Pdf, annotation: &Dict<'_>) -> Vec<AnnotationAction> {
    let mut actions = Vec::new();
    if let Some(action) = annotation.get::<Dict<'_>>(b"A")
        && let Some(action) = annotation_action(pdf, &action, "A")
    {
        actions.push(action);
    } else if annotation.get::<Array<'_>>(b"Dest").is_some()
        && let Some(destination) = link_destination(pdf, annotation)
    {
        actions.push(AnnotationAction {
            event: "A".to_owned(),
            kind: "GoTo".to_owned(),
            target: Some(LinkTarget::Page(destination.page)),
            parameters: Vec::new(),
            next: Vec::new(),
        });
    }
    if let Some(additional) = annotation.get::<Dict<'_>>(b"AA") {
        let mut keys = additional
            .keys()
            .map(|name| String::from_utf8_lossy(name.as_ref()).into_owned())
            .collect::<Vec<_>>();
        keys.sort();
        for key in keys {
            if let Some(action) = additional.get::<Dict<'_>>(key.as_bytes())
                && let Some(action) = annotation_action(pdf, &action, &key)
            {
                actions.push(action);
            }
        }
    }
    actions
}

fn annotation_action(pdf: &Pdf, action: &Dict<'_>, event: &str) -> Option<AnnotationAction> {
    let mut remaining = 128usize;
    annotation_action_inner(pdf, action, event, 0, &mut remaining)
}

fn annotation_action_inner(
    pdf: &Pdf,
    action: &Dict<'_>,
    event: &str,
    depth: usize,
    remaining: &mut usize,
) -> Option<AnnotationAction> {
    if depth > 16 || *remaining == 0 {
        return None;
    }
    *remaining -= 1;
    let kind = action.get::<Name<'_>>(b"S")?;
    let kind = String::from_utf8_lossy(kind.as_ref()).into_owned();
    let target = match kind.as_str() {
        "URI" => action
            .get::<Object<'_>>(b"URI")
            .and_then(|object| match object {
                Object::String(uri) => {
                    let uri = String::from_utf8_lossy(uri.as_bytes()).into_owned();
                    (!uri.is_empty()).then_some(LinkTarget::Uri(uri))
                }
                _ => None,
            }),
        "GoTo" => action
            .get::<Object<'_>>(b"D")
            .and_then(|target| action_destination(pdf, target))
            .map(|destination| LinkTarget::Page(destination.page)),
        _ => None,
    };
    let mut parameters = Vec::new();
    for (key, _) in action.entries() {
        let key = String::from_utf8_lossy(key.as_ref()).into_owned();
        if key == "S"
            || key == "Next"
            || (key == "URI" && kind == "URI" && target.is_some())
            || (key == "D" && kind == "GoTo" && target.is_some())
        {
            continue;
        }
        if let Some(value) = action
            .get::<Object<'_>>(key.as_bytes())
            .and_then(|object| annotation_action_value(&object))
        {
            parameters.push((key, value));
        }
    }
    parameters.sort_by(|left, right| left.0.cmp(&right.0));
    let mut next = Vec::new();
    if depth < 16
        && let Some(next_object) = action.get::<Object<'_>>(b"Next")
    {
        match next_object {
            Object::Dict(next_action) => {
                if let Some(action) =
                    annotation_action_inner(pdf, &next_action, event, depth + 1, remaining)
                {
                    next.push(action);
                }
            }
            Object::Array(next_actions) => {
                for next_action in next_actions.iter::<Dict<'_>>() {
                    if *remaining == 0 {
                        break;
                    }
                    if let Some(action) =
                        annotation_action_inner(pdf, &next_action, event, depth + 1, remaining)
                    {
                        next.push(action);
                    }
                }
            }
            _ => {}
        }
    }
    Some(AnnotationAction {
        event: event.to_owned(),
        kind,
        target,
        parameters,
        next,
    })
}

fn annotation_action_value(object: &Object<'_>) -> Option<AnnotationActionValue> {
    let mut remaining = 256usize;
    annotation_action_value_inner(object, &mut remaining)
}

fn annotation_action_value_inner(
    object: &Object<'_>,
    remaining: &mut usize,
) -> Option<AnnotationActionValue> {
    if *remaining == 0 {
        return None;
    }
    *remaining -= 1;
    match object {
        Object::String(_) => pdf_object_text(object).map(AnnotationActionValue::Text),
        Object::Name(name) => Some(AnnotationActionValue::Name(
            String::from_utf8_lossy(name).into_owned(),
        )),
        Object::Number(number) => Some(AnnotationActionValue::Number(number.as_f64().to_string())),
        Object::Boolean(value) => Some(AnnotationActionValue::Boolean(*value)),
        Object::Null(_) => Some(AnnotationActionValue::Null),
        Object::Array(array) => {
            let mut values = Vec::new();
            for value in array.iter::<Object<'_>>() {
                if *remaining == 0 {
                    break;
                }
                if let Some(value) = annotation_action_value_inner(&value, remaining) {
                    values.push(value);
                }
            }
            Some(AnnotationActionValue::Array(values))
        }
        Object::Dict(dict) => {
            let mut values = Vec::new();
            for (key, _) in dict.entries() {
                if *remaining == 0 {
                    break;
                }
                let key = String::from_utf8_lossy(key.as_ref()).into_owned();
                if let Some(value) = dict
                    .get::<Object<'_>>(key.as_bytes())
                    .and_then(|value| annotation_action_value_inner(&value, remaining))
                {
                    values.push((key, value));
                }
            }
            Some(AnnotationActionValue::Dictionary(values))
        }
        _ => None,
    }
}

fn action_destination(pdf: &Pdf, target: Object<'_>) -> Option<Destination> {
    let catalog = root_catalog(pdf)?;
    let indices = page_indices(pdf);
    let walker = OutlineWalker {
        pdf,
        page_indices: indices,
        destinations: named_destinations(&catalog),
        seen: HashSet::new(),
        count: 0,
    };
    walker.resolve_destination(target)
}

fn annotation_parameters(annotation: &Dict<'_>) -> Vec<(String, String)> {
    const KNOWN: &[&str] = &[
        "AA",
        "AP",
        "AS",
        "A",
        "Border",
        "CA",
        "Contents",
        "C",
        "F",
        "M",
        "NM",
        "OC",
        "P",
        "Rect",
        "StructParent",
        "Subtype",
        "T",
        "Type",
    ];
    let mut parameters = Vec::new();
    for (key, _) in annotation.entries() {
        let key = String::from_utf8_lossy(key.as_ref()).into_owned();
        if KNOWN.contains(&key.as_str()) {
            continue;
        }
        if let Some(value) = annotation.get::<Object<'_>>(key.as_bytes()) {
            let value = match &value {
                Object::String(_) | Object::Name(_) | Object::Boolean(_) => pdf_object_text(&value),
                Object::Number(number) => Some(number.as_f64().to_string()),
                _ => None,
            };
            if let Some(value) = value {
                parameters.push((key, value));
            }
        }
    }
    parameters.sort_by(|left, right| left.0.cmp(&right.0));
    parameters
}

fn annotation_rect(annotation: &Dict<'_>) -> Option<Rect> {
    let values: Vec<f64> = annotation
        .get::<Array<'_>>(b"Rect")?
        .iter::<Object<'_>>()
        .filter_map(|object| match object {
            Object::Number(number) => Some(number.as_f64()),
            _ => None,
        })
        .collect();
    if values.len() < 4 {
        return None;
    }
    let (x1, y1, x2, y2) = (values[0], values[1], values[2], values[3]);
    Some(Rect::new(
        x1.min(x2),
        y1.min(y2),
        (x2 - x1).abs(),
        (y2 - y1).abs(),
    ))
}

fn annotation_color(array: &Array<'_>) -> Option<Rgba> {
    let values: Vec<f64> = array
        .iter::<Object<'_>>()
        .filter_map(|object| number_of_object(&object))
        .collect();
    let channel = |value: f64| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    let source = |values: &[f64]| match values.len() {
        1 => Some(ColorSource::Gray(values[0] as f32)),
        3 => Some(ColorSource::Rgb([
            values[0] as f32,
            values[1] as f32,
            values[2] as f32,
        ])),
        4 => Some(ColorSource::Cmyk([
            values[0] as f32,
            values[1] as f32,
            values[2] as f32,
            values[3] as f32,
        ])),
        _ => None,
    };
    let attach = |color: Rgba| match source(&values) {
        Some(source) => color.with_source(source),
        None => color,
    };
    match values.len() {
        1 => {
            let gray = channel(values[0]);
            Some(attach(Rgba::new(gray, gray, gray, 255)))
        }
        3 => Some(attach(Rgba::new(
            channel(values[0]),
            channel(values[1]),
            channel(values[2]),
            255,
        ))),
        4 => {
            let (c, m, y, k) = (
                u32::from(channel(values[0])),
                u32::from(channel(values[1])),
                u32::from(channel(values[2])),
                u32::from(channel(values[3])),
            );
            Some(attach(Rgba::new(
                ((255 - c) * (255 - k) / 255) as u8,
                ((255 - m) * (255 - k) / 255) as u8,
                ((255 - y) * (255 - k) / 255) as u8,
                255,
            )))
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn read_form_field(
    field: &Dict<'_>,
    prefix: &str,
    inherited_kind: Option<&str>,
    inherited_flags: i64,
    inherited_da: Option<&str>,
    inherited_quadding: Option<i64>,
    inherited_mapping_name: Option<&str>,
    inherited_rich_text: Option<&str>,
    inherited_default_style: Option<&str>,
    inherited_value: Option<&str>,
    inherited_default_value: Option<&str>,
    inherited_tooltip: Option<&str>,
    widgets: &HashMap<ObjectIdentifier, FormFieldWidgetInfo>,
    data: &mut CatalogData,
    seen: &mut HashSet<ObjectIdentifier>,
    count: &mut usize,
    depth: usize,
) {
    if depth > MAX_DEPTH || *count >= MAX_ENTRIES {
        return;
    }
    if let Some(id) = field.obj_id()
        && !seen.insert(id)
    {
        return;
    }
    *count += 1;
    let kind = field
        .get::<Name<'_>>(b"FT")
        .map(|name| String::from_utf8_lossy(name.as_ref()).into_owned())
        .or_else(|| inherited_kind.map(str::to_owned));
    let flags = field
        .get::<Object<'_>>(b"Ff")
        .and_then(|object| number_of_object(&object))
        .map(|value| value as i64)
        .unwrap_or(inherited_flags);
    let tooltip = field
        .get::<Object<'_>>(b"TU")
        .and_then(|object| pdf_object_text(&object))
        .or_else(|| inherited_tooltip.map(str::to_owned));
    let mapping_name = field
        .get::<Object<'_>>(b"TM")
        .and_then(|object| pdf_object_text(&object))
        .or_else(|| inherited_mapping_name.map(str::to_owned));
    let rich_text = field
        .get::<Object<'_>>(b"RV")
        .and_then(|object| pdf_object_text(&object))
        .or_else(|| inherited_rich_text.map(str::to_owned));
    let default_style = field
        .get::<Object<'_>>(b"DS")
        .and_then(|object| pdf_object_text(&object))
        .or_else(|| inherited_default_style.map(str::to_owned));
    let mut options = Vec::new();
    let mut option_exports = Vec::new();
    if let Some(array) = field.get::<Array<'_>>(b"Opt") {
        for object in array.iter::<Object<'_>>() {
            match object {
                Object::Array(pair) => {
                    let values: Vec<String> = pair
                        .iter::<Object<'_>>()
                        .filter_map(|item| pdf_object_text(&item))
                        .collect();
                    let export = values.first().cloned().unwrap_or_default();
                    let display = values.last().cloned().unwrap_or_else(|| export.clone());
                    options.push(display);
                    option_exports.push(export);
                }
                other => {
                    let value = pdf_object_text(&other).unwrap_or_default();
                    options.push(value.clone());
                    option_exports.push(value);
                }
            }
        }
    }
    let partial = field
        .get::<Object<'_>>(b"T")
        .and_then(|object| pdf_object_text(&object))
        .unwrap_or_default();
    let name = if prefix.is_empty() {
        partial.clone()
    } else if partial.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}.{partial}")
    };
    let value_object = field.get::<Object<'_>>(b"V");
    let value = value_object
        .as_ref()
        .and_then(|object| match object {
            Object::Dict(_) => None,
            other => pdf_object_text(other),
        })
        .or_else(|| inherited_value.map(str::to_owned));
    let default_value = field
        .get::<Object<'_>>(b"DV")
        .and_then(|object| match object {
            Object::Dict(_) => None,
            other => pdf_object_text(&other),
        })
        .or_else(|| inherited_default_value.map(str::to_owned));
    let selected_indices = field
        .get::<Array<'_>>(b"I")
        .map(|array| {
            array
                .iter::<Object<'_>>()
                .filter_map(|object| number_of_object(&object))
                .map(|value| value as i64)
                .collect()
        })
        .unwrap_or_default();
    let default_appearance = field
        .get::<Object<'_>>(b"DA")
        .and_then(|object| pdf_object_text(&object))
        .or_else(|| inherited_da.map(str::to_owned));
    let quadding = field
        .get::<Object<'_>>(b"Q")
        .and_then(|object| number_of_object(&object))
        .map(|value| value as i64)
        .or(inherited_quadding);
    let max_length = field
        .get::<Object<'_>>(b"MaxLen")
        .and_then(|object| number_of_object(&object))
        .map(|value| value as i64);
    let mut field_widgets = Vec::new();
    if field
        .get::<Name<'_>>(b"Subtype")
        .is_some_and(|subtype| subtype.as_ref() == b"Widget")
        && let Some(widget) = field.obj_id().and_then(|id| widgets.get(&id))
    {
        field_widgets.push(widget.clone());
    }
    if let Some(kids) = field.get::<Array<'_>>(b"Kids") {
        for kid in kids.iter::<Dict<'_>>() {
            let named = kid
                .get::<Object<'_>>(b"T")
                .and_then(|object| pdf_object_text(&object))
                .is_some_and(|name| !name.is_empty());
            if named {
                continue;
            }
            if let Some(widget) = kid.obj_id().and_then(|id| widgets.get(&id)) {
                field_widgets.push(widget.clone());
            }
        }
    }
    if !partial.is_empty() {
        if let Some(id) = field.obj_id() {
            data.field_names.insert(id, name.clone());
        }
        data.form_fields.push(FormFieldInfo {
            name: name.clone(),
            kind: kind.clone(),
            value: value.clone(),
            flags,
            tooltip: tooltip.clone(),
            mapping_name: mapping_name.clone(),
            rich_text: rich_text.clone(),
            default_style: default_style.clone(),
            options,
            option_exports,
            default_value: default_value.clone(),
            selected_indices,
            default_appearance: default_appearance.clone(),
            quadding,
            max_length,
            additional_actions: additional_action_keys(field),
            widgets: field_widgets,
        });
    }
    if let Some(Object::Dict(signature)) = value_object.as_ref()
        && (kind.as_deref() == Some("Sig")
            || signature
                .get::<Name<'_>>(b"Type")
                .is_some_and(|name| name.as_ref() == b"Sig"))
    {
        data.signatures.push(signature_info(signature, &name));
    }
    if let Some(kids) = field.get::<Array<'_>>(b"Kids") {
        for kid in kids.iter::<Dict<'_>>() {
            read_form_field(
                &kid,
                &name,
                kind.as_deref(),
                flags,
                default_appearance.as_deref(),
                quadding,
                mapping_name.as_deref(),
                rich_text.as_deref(),
                default_style.as_deref(),
                value.as_deref(),
                default_value.as_deref(),
                tooltip.as_deref(),
                widgets,
                data,
                seen,
                count,
                depth + 1,
            );
        }
    }
}

/// Resolves a page label from the catalog `/PageLabels` number tree.
pub(crate) fn page_label(pdf: &Pdf, index: usize) -> Option<String> {
    let catalog = root_catalog(pdf)?;
    let labels = catalog.get::<Dict>(b"PageLabels")?;
    let mut entries = Vec::new();
    let mut count = 0;
    collect_page_labels(&labels, &mut entries, &mut count, 0);
    let mut best: Option<(i64, Dict<'_>)> = None;
    for (key, dict) in entries {
        if key <= index as i64 && best.as_ref().is_none_or(|(current, _)| key >= *current) {
            best = Some((key, dict));
        }
    }
    let (start_key, dict) = best?;
    let prefix = dict
        .get::<Object<'_>>(b"P")
        .and_then(|object| match object {
            Object::String(string) => Some(decode_pdf_string(string.as_bytes())),
            _ => None,
        })
        .unwrap_or_default();
    let style = dict
        .get::<Name<'_>>(b"S")
        .map(|name| name.as_ref().to_vec());
    let start = dict
        .get::<Object<'_>>(b"St")
        .and_then(|object| number_of_object(&object))
        .unwrap_or(1.0) as i64;
    let value = start + (index as i64 - start_key);
    let number = match style.as_deref() {
        Some(b"D") => value.to_string(),
        Some(b"R") => roman(value, true),
        Some(b"r") => roman(value, false),
        Some(b"A") => alphabetic(value, true),
        Some(b"a") => alphabetic(value, false),
        _ => return (!prefix.is_empty()).then_some(prefix),
    };
    Some(format!("{prefix}{number}"))
}

fn collect_page_labels<'a>(
    tree: &Dict<'a>,
    out: &mut Vec<(i64, Dict<'a>)>,
    count: &mut usize,
    depth: usize,
) {
    if depth > MAX_DEPTH || *count >= MAX_ENTRIES {
        return;
    }
    if let Some(nums) = tree.get::<Array<'a>>(b"Nums") {
        let values: Vec<Object<'a>> = nums.iter::<Object<'a>>().collect();
        let mut offset = 0;
        while offset + 1 < values.len() {
            let key_object = &values[offset];
            let dict_object = &values[offset + 1];
            offset += 2;
            let Some(key) = number_of_object(key_object).map(|value| value as i64) else {
                continue;
            };
            let Object::Dict(dict) = dict_object else {
                continue;
            };
            out.push((key, dict.clone()));
            *count += 1;
            if *count >= MAX_ENTRIES {
                return;
            }
        }
    }
    if let Some(kids) = tree.get::<Array<'a>>(b"Kids") {
        for kid in kids.iter::<Dict<'a>>() {
            collect_page_labels(&kid, out, count, depth + 1);
        }
    }
}

fn number_of_object(object: &Object<'_>) -> Option<f64> {
    match object {
        Object::Number(number) => Some(number.as_f64()),
        _ => None,
    }
}

fn roman(value: i64, uppercase: bool) -> String {
    if value <= 0 {
        return value.to_string();
    }
    let mut value = value;
    let mut result = String::new();
    for (amount, symbol) in [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ] {
        while value >= amount {
            result.push_str(symbol);
            value -= amount;
        }
    }
    if uppercase {
        result
    } else {
        result.to_ascii_lowercase()
    }
}

fn alphabetic(value: i64, uppercase: bool) -> String {
    if value <= 0 {
        return value.to_string();
    }
    let mut value = value;
    let mut result = String::new();
    while value > 0 {
        value -= 1;
        let byte = b'A' + (value % 26) as u8;
        result.insert(0, char::from(byte));
        value /= 26;
    }
    if uppercase {
        result
    } else {
        result.to_ascii_lowercase()
    }
}

/// Resolves an annotation or action destination to a page and point.
pub(crate) fn link_destination(pdf: &Pdf, annotation: &Dict<'_>) -> Option<Destination> {
    let catalog = root_catalog(pdf)?;
    let walker = OutlineWalker {
        pdf,
        page_indices: page_indices(pdf),
        destinations: named_destinations(&catalog),
        seen: HashSet::new(),
        count: 0,
    };
    walker.destination_of(annotation)
}

pub(crate) fn root_catalog<'a>(pdf: &'a Pdf) -> Option<Dict<'a>> {
    let xref = pdf.xref();
    xref.get::<Dict<'a>>(xref.root_id())
}

// ---------------------------------------------------------------------------
// Outline
// ---------------------------------------------------------------------------

struct OutlineWalker<'a> {
    pdf: &'a Pdf,
    page_indices: HashMap<ObjectIdentifier, usize>,
    destinations: HashMap<Vec<u8>, Object<'a>>,
    seen: HashSet<ObjectIdentifier>,
    count: usize,
}

impl<'a> OutlineWalker<'a> {
    fn siblings(&mut self, first: &Dict<'a>, depth: usize) -> Vec<OutlineItem> {
        let mut items = Vec::new();
        if depth > MAX_DEPTH {
            return items;
        }
        let mut current = Some(first.clone());
        while let Some(item) = current {
            if self.count >= MAX_ENTRIES {
                break;
            }
            if let Some(id) = item.obj_id()
                && !self.seen.insert(id)
            {
                break;
            }
            self.count += 1;
            current = item.get::<Dict<'a>>(b"Next");
            if let Some(entry) = self.item(&item, depth) {
                items.push(entry);
            }
        }
        items
    }

    fn item(&mut self, item: &Dict<'a>, depth: usize) -> Option<OutlineItem> {
        let title = item
            .get::<PdfString<'a>>(b"Title")
            .map(|title| decode_pdf_string(title.as_bytes()))?;
        let destination = self.destination_of(item)?;
        let children = if depth < MAX_DEPTH {
            item.get::<Dict<'a>>(b"First")
                .map(|first| self.siblings(&first, depth + 1))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Some(OutlineItem {
            title,
            destination,
            children,
        })
    }

    fn destination_of(&self, item: &Dict<'a>) -> Option<Destination> {
        let destination = item.get::<Object<'a>>(b"Dest").or_else(|| {
            let action = item.get::<Dict<'a>>(b"A")?;
            let kind = action.get::<Name<'a>>(b"S")?;
            let kind: &[u8] = &kind;
            if kind != b"GoTo" {
                return None;
            }
            action.get::<Object<'a>>(b"D")
        })?;
        self.resolve_destination(destination)
    }

    fn resolve_destination(&self, destination: Object<'a>) -> Option<Destination> {
        match destination {
            Object::Array(array) => self.explicit_destination(&array),
            Object::String(key) => self.named_destination(key.as_bytes()),
            Object::Name(key) => {
                let key: &[u8] = &key;
                self.named_destination(key)
            }
            Object::Dict(dict) => {
                let inner = dict.get::<Object<'a>>(b"D")?;
                match inner {
                    Object::Array(array) => self.explicit_destination(&array),
                    Object::String(key) => self.named_destination(key.as_bytes()),
                    Object::Name(key) => {
                        let key: &[u8] = &key;
                        self.named_destination(key)
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn named_destination(&self, key: &[u8]) -> Option<Destination> {
        let value = self.destinations.get(key).cloned().or_else(|| {
            let decoded = decode_pdf_string(key);
            self.destinations.get(decoded.as_bytes()).cloned()
        })?;
        match value {
            Object::Array(array) => self.explicit_destination(&array),
            Object::Dict(dict) => {
                let inner = dict.get::<Object<'a>>(b"D")?;
                if let Object::Array(array) = inner {
                    self.explicit_destination(&array)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn explicit_destination(&self, array: &Array<'a>) -> Option<Destination> {
        let first = array.raw_iter().next()?;
        let page = match first {
            MaybeRef::Ref(reference) => *self.page_indices.get(&reference.into())?,
            // A few producers write a zero-based page number instead of a reference.
            MaybeRef::NotRef(Object::Number(number)) => {
                let index = number.as_i64();
                if index < 0 {
                    return None;
                }
                let index = usize::try_from(index).ok()?;
                if index >= self.pdf.pages().len() {
                    return None;
                }
                index
            }
            _ => return None,
        };
        let crop = self.pdf.pages().get(page)?.intersected_crop_box();
        let mut arguments = array.iter::<Object<'a>>();
        // The first element is the page object reference; for indirect references
        // `iter::<Object>` may skip it, so discard whatever it yields before the
        // destination type instead of requiring a value.
        let _ = arguments.next();
        let kind = match arguments.next()? {
            Object::Name(name) => name,
            _ => return None,
        };
        let kind: &[u8] = &kind;
        let point = match kind {
            b"XYZ" => {
                let left = next_coordinate(&mut arguments, crop.x0);
                let top = next_coordinate(&mut arguments, crop.y1);
                ((left - crop.x0) * PT_TO_MM, (crop.y1 - top) * PT_TO_MM)
            }
            b"Fit" | b"FitB" => (0.0, 0.0),
            b"FitH" | b"FitBH" => {
                let top = next_coordinate(&mut arguments, crop.y1);
                (0.0, (crop.y1 - top) * PT_TO_MM)
            }
            b"FitV" | b"FitBV" => {
                let left = next_coordinate(&mut arguments, crop.x0);
                ((left - crop.x0) * PT_TO_MM, 0.0)
            }
            b"FitR" => {
                let left = next_coordinate(&mut arguments, crop.x0);
                let _bottom = next_coordinate(&mut arguments, crop.y0);
                let _right = next_coordinate(&mut arguments, crop.x1);
                let top = next_coordinate(&mut arguments, crop.y1);
                ((left - crop.x0) * PT_TO_MM, (crop.y1 - top) * PT_TO_MM)
            }
            _ => return None,
        };
        Some(Destination {
            page,
            point: Point::new(point.0, point.1),
        })
    }
}

fn next_coordinate<'a>(arguments: &mut impl Iterator<Item = Object<'a>>, fallback: f64) -> f64 {
    match arguments.next() {
        Some(Object::Number(number)) => number.as_f64(),
        _ => fallback,
    }
}

fn named_destinations<'a>(catalog: &Dict<'a>) -> HashMap<Vec<u8>, Object<'a>> {
    let mut destinations = HashMap::new();
    // PDF 1.1 stored named destinations directly in the catalog's /Dests dictionary.
    if let Some(legacy) = catalog.get::<Dict<'a>>(b"Dests") {
        for name in legacy.keys() {
            let key: &[u8] = &name;
            if let Some(value) = legacy.get::<Object<'a>>(key) {
                destinations.insert(key.to_vec(), value);
            }
        }
    }
    // PDF 1.2 moved them into the /Names dictionary's /Dests name tree.
    if let Some(tree) = catalog
        .get::<Dict<'a>>(b"Names")
        .and_then(|names| names.get::<Dict<'a>>(b"Dests"))
    {
        let mut seen = HashSet::new();
        let mut count = 0;
        walk_name_tree(&tree, 0, &mut seen, &mut count, &mut |key, value| {
            let raw = key.to_vec();
            let decoded = decode_pdf_string(&raw).into_bytes();
            destinations.insert(raw.clone(), value.clone());
            if decoded != raw {
                destinations.insert(decoded, value);
            }
        });
    }
    destinations
}

fn page_indices(pdf: &Pdf) -> HashMap<ObjectIdentifier, usize> {
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    if let Some(catalog) = root_catalog(pdf)
        && let Some(pages) = catalog.get::<Dict>(b"Pages")
    {
        collect_page_ids(&pages, 0, &mut seen, &mut ids);
    }
    ids.into_iter()
        .enumerate()
        .map(|(index, id)| (id, index))
        .collect()
}

fn collect_page_ids(
    node: &Dict,
    depth: usize,
    seen: &mut HashSet<ObjectIdentifier>,
    pages: &mut Vec<ObjectIdentifier>,
) {
    if depth > MAX_DEPTH {
        return;
    }
    if let Some(id) = node.obj_id()
        && !seen.insert(id)
    {
        return;
    }
    if let Some(kids) = node.get::<Array>(b"Kids") {
        for kid in kids.iter::<Dict>() {
            collect_page_ids(&kid, depth + 1, seen, pages);
        }
    } else if let Some(id) = node.obj_id() {
        pages.push(id);
    }
}

// ---------------------------------------------------------------------------
// Name trees and embedded files
// ---------------------------------------------------------------------------

fn walk_name_tree<'a>(
    node: &Dict<'a>,
    depth: usize,
    seen: &mut HashSet<ObjectIdentifier>,
    count: &mut usize,
    visit: &mut impl FnMut(&[u8], Object<'a>),
) {
    if depth > MAX_DEPTH {
        return;
    }
    if let Some(id) = node.obj_id()
        && !seen.insert(id)
    {
        return;
    }
    if let Some(names) = node.get::<Array<'a>>(b"Names") {
        let mut entries = names.iter::<Object<'a>>();
        while let Some(key) = entries.next() {
            let Some(value) = entries.next() else {
                break;
            };
            if *count >= MAX_ENTRIES {
                return;
            }
            *count += 1;
            match key {
                Object::String(key) => visit(key.as_bytes(), value),
                Object::Name(key) => {
                    let key: &[u8] = &key;
                    visit(key, value);
                }
                _ => {}
            }
        }
    }
    if let Some(kids) = node.get::<Array<'a>>(b"Kids") {
        for kid in kids.iter::<Dict<'a>>() {
            walk_name_tree(&kid, depth + 1, seen, count, visit);
        }
    }
}

struct EmbeddedFile {
    name: String,
    format: Option<String>,
    stream: ObjectIdentifier,
    size: u64,
    created: Option<DateTime>,
}

fn embedded_file<'a>(pdf: &'a Pdf, tree_key: &[u8], value: Object<'a>) -> Option<EmbeddedFile> {
    let specification = match value {
        Object::Dict(dict) => dict,
        _ => return None,
    };
    let name = text_string(&specification, b"UF")
        .or_else(|| text_string(&specification, b"F"))
        .or_else(|| {
            let key = decode_pdf_string(tree_key);
            (!key.is_empty()).then_some(key)
        })?;
    let embedded = specification.get::<Dict<'a>>(b"EF")?;
    let (stream_id, stream) = embedded_stream(pdf, &embedded)?;
    let format = stream
        .dict()
        .get::<Name<'a>>(b"Subtype")
        .map(|subtype| {
            let subtype: &[u8] = &subtype;
            String::from_utf8_lossy(subtype).trim().to_owned()
        })
        .filter(|format| !format.is_empty())
        .or_else(|| {
            name.rsplit_once('.')
                .map(|(_, extension)| extension.to_ascii_lowercase())
                .filter(|extension| !extension.is_empty())
        });
    let size = stream
        .decoded()
        .map_or_else(|_| stream.raw_data().len() as u64, |data| data.len() as u64);
    let created = specification
        .get::<Dict<'_>>(b"Params")
        .and_then(|params| params.get::<Object<'_>>(b"CreationDate"))
        .and_then(|object| pdf_object_text(&object))
        .and_then(|text| parse_pdf_date(&text));
    Some(EmbeddedFile {
        name,
        format,
        stream: stream_id,
        size,
        created,
    })
}

fn text_string<'a>(dict: &Dict<'a>, key: &[u8]) -> Option<String> {
    let text = dict.get::<PdfString<'a>>(key)?;
    let text = decode_pdf_string(text.as_bytes());
    (!text.is_empty()).then_some(text)
}

fn embedded_stream<'a>(
    pdf: &'a Pdf,
    embedded: &Dict<'a>,
) -> Option<(ObjectIdentifier, Stream<'a>)> {
    // /UF is the Unicode file specification and takes precedence over /F.
    for key in [b"UF".as_slice(), b"F".as_slice()] {
        let Some(reference) = embedded.get_ref(key) else {
            continue;
        };
        let id: ObjectIdentifier = reference.into();
        if let Some(stream) = pdf.xref().get::<Stream<'a>>(id) {
            return Some((id, stream));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::byte_range_covers_file;

    #[test]
    fn checks_signature_byte_range_coverage() {
        assert!(byte_range_covers_file(Some([0, 100, 120, 80]), 200));
        assert!(!byte_range_covers_file(Some([10, 90, 120, 80]), 200));
        assert!(!byte_range_covers_file(Some([0, 100, 110, 80]), 200));
        assert!(!byte_range_covers_file(None, 200));
    }
}
