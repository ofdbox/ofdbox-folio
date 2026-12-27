//! OFD digital signature metadata exposed through `DocumentInfo`.
//!
//! The signature index lists each signature ID, type and description location. The
//! description supplies the provider, method, signing time, references and stamp
//! annotations; its `SignedValue` file is attached as raw signature contents when it can be
//! read. OFD-specific values that do not have format-neutral `SignatureInfo` fields are
//! retained in `SignatureInfo::attributes`. Malformed or missing description files are
//! skipped so a single bad signature does not hide the rest.

use ofdbox_core::model::definition::StLoc;
use ofdbox_core::model::signature::Signature;
use ofdbox_core::model::signatures::SignatureRef;
use ofdbox_folio_ir::SignatureInfo;

use crate::annotations::parse_ofd_date;
use crate::package::{Ctx, Loaded};

/// Reads signature metadata from the signature index linked by `OFD.xml`.
pub(crate) fn read(root: &Ctx, location: Option<&StLoc>) -> Vec<SignatureInfo> {
    let Some(location) = location else {
        return Vec::new();
    };
    let Ok(index) = root.load_signatures(location) else {
        return Vec::new();
    };

    let mut signatures = Vec::new();
    for reference in &index.data.signatures {
        let Ok(description) = index.context().load_signature(&reference.base_loc) else {
            continue;
        };
        signatures.push(signature_info(reference, &description));
    }
    signatures
}

fn signature_info(reference: &SignatureRef, description: &Loaded<Signature>) -> SignatureInfo {
    let signed_info = &description.data.signed_info;
    let signed_at = signed_info
        .signature_date_time
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let signed_at_datetime = signed_at.as_deref().and_then(parse_ofd_date);
    let signed_value = &description.data.signed_value;
    let signed_value_entry = description.context().resolve_existing(signed_value);
    let contents = description
        .context()
        .read_entry(signed_value)
        .unwrap_or_default();
    let seal = signed_info
        .seal
        .as_ref()
        .and_then(|seal| description.context().read_entry(&seal.base_loc).ok());

    let mut attributes = Vec::new();
    push_attribute(
        &mut attributes,
        "ofd.type",
        reference.signature_type().map(str::to_owned),
    );
    push_attribute(
        &mut attributes,
        "ofd.base_loc",
        Some(reference.base_loc.as_str().to_owned()),
    );
    push_attribute(
        &mut attributes,
        "ofd.entry",
        Some(description.location().as_str().to_owned()),
    );
    push_attribute(
        &mut attributes,
        "ofd.provider",
        Some(signed_info.provider.provider_name.clone()),
    );
    push_attribute(
        &mut attributes,
        "ofd.provider.company",
        signed_info.provider.company.clone(),
    );
    push_attribute(
        &mut attributes,
        "ofd.provider.version",
        signed_info.provider.version.clone(),
    );
    push_attribute(
        &mut attributes,
        "ofd.provider.protocol_version",
        signed_info.provider.protocol_version.clone(),
    );
    push_attribute(
        &mut attributes,
        "ofd.provider.extend_data",
        signed_info.provider.extend_data.clone(),
    );
    push_attribute(
        &mut attributes,
        "ofd.signature_method",
        signed_info.signature_method.clone(),
    );
    push_attribute(
        &mut attributes,
        "ofd.check_method",
        signed_info.references.check_method().map(str::to_owned),
    );
    push_attribute(
        &mut attributes,
        "ofd.signed_value",
        Some(signed_value.as_str().to_owned()),
    );
    push_attribute(
        &mut attributes,
        "ofd.signed_value_entry",
        signed_value_entry,
    );
    if let Some(seal) = &signed_info.seal {
        push_attribute(
            &mut attributes,
            "ofd.seal_base_loc",
            Some(seal.base_loc.as_str().to_owned()),
        );
    }
    for (index, reference) in signed_info.references.references.iter().enumerate() {
        let prefix = format!("ofd.reference.{index}");
        push_attribute(
            &mut attributes,
            format!("{prefix}.file_ref"),
            Some(reference.file_ref.as_str().to_owned()),
        );
        push_attribute(
            &mut attributes,
            format!("{prefix}.check_value"),
            Some(reference.check_value.clone()),
        );
    }
    for (index, stamp) in signed_info.stamp_annots.iter().enumerate() {
        let prefix = format!("ofd.stamp_annot.{index}");
        push_attribute(
            &mut attributes,
            format!("{prefix}.id"),
            Some(stamp.id.clone()),
        );
        push_attribute(
            &mut attributes,
            format!("{prefix}.page_ref"),
            Some(stamp.page_ref.clone()),
        );
        push_attribute(
            &mut attributes,
            format!("{prefix}.boundary"),
            Some(stamp.boundary.to_string()),
        );
        if let Some(clip) = stamp.clip {
            push_attribute(
                &mut attributes,
                format!("{prefix}.clip"),
                Some(clip.to_string()),
            );
        }
    }

    SignatureInfo {
        name: Some(reference.id.clone()),
        signed_at,
        signed_at_datetime,
        contents_bytes: contents.len(),
        contents,
        seal,
        attributes,
        ..SignatureInfo::default()
    }
}

fn push_attribute(
    attributes: &mut Vec<(String, String)>,
    name: impl Into<String>,
    value: Option<String>,
) {
    if let Some(value) = value {
        let value = value.trim();
        if !value.is_empty() {
            attributes.push((name.into(), value.to_owned()));
        }
    }
}
