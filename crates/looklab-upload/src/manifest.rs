// SPDX-License-Identifier: AGPL-3.0-or-later
//! Batch manifest: fixed-schema, postcard-encoded, canonical by field order
//! ([docs/03 §2.3](../../../docs/03-data-model.md)).

use looklab_meta::DrPriorityEvidence;
use looklab_samples::RerenderGroupId;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use crate::ids::{
    BodyId, CardDeclaration, CommunitySnapshotVersion, ContributionKind, ControlKey,
    ControlSettings, FirmwareVersionString, Intent, SettingSource, SimKey,
};
use crate::metadata::ManifestMetadata;
use crate::nonce::ManifestHash;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BlobKind {
    Samples,
    PatchTable,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ManifestImage {
    pub meta: ManifestMetadata,
    pub rerender_group: Option<RerenderGroupId>,
    pub blob_sha256: [u8; 32],
    pub blob_kind: BlobKind,
}

#[derive(Deserialize)]
struct ManifestImageWire {
    meta: ManifestMetadata,
    rerender_group: Option<[u8; 16]>,
    blob_sha256: [u8; 32],
    blob_kind: BlobKind,
}

impl<'de> Deserialize<'de> for ManifestImage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ManifestImageWire::deserialize(deserializer)?;
        Ok(Self {
            meta: wire.meta,
            rerender_group: wire.rerender_group.map(RerenderGroupId::new),
            blob_sha256: wire.blob_sha256,
            blob_kind: wire.blob_kind,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RenderClass {
    Colour,
    Monochrome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonochromeAuthorization {
    #[serde(rename = "model_development_180_days")]
    ModelDevelopment180Days,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimSelection<'a> {
    Resolved(&'a SimKey),
    Unresolved,
}

impl SimSelection<'_> {
    pub const UNRESOLVED_WIRE: &'static str = looklab_schema::UNRESOLVED_SIM_WIRE;

    pub fn from_wire(key: &SimKey) -> SimSelection<'_> {
        if key.as_str() == Self::UNRESOLVED_WIRE {
            SimSelection::Unresolved
        } else {
            SimSelection::Resolved(key)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchManifest {
    pub kind: ContributionKind,
    pub intent: Intent,
    pub render_class: RenderClass,
    pub monochrome_authorization: Option<MonochromeAuthorization>,
    pub body: BodyId,
    pub firmware_version: FirmwareVersionString,
    pub sim_key: SimKey,
    pub community_snapshot_version: CommunitySnapshotVersion,
    pub settings: ControlSettings,
    pub images: Vec<ManifestImage>,
}

/// Typed per-render evidence that holds a batch out of the ordinary control fit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PendingMode {
    DynamicRangePriority(Vec<DrPriorityEvidence>),
}

impl PendingMode {
    pub(crate) fn valid_for(&self, manifest: &BatchManifest) -> bool {
        match self {
            Self::DynamicRangePriority(evidence) => {
                evidence.len() == manifest.images.len()
                    && evidence.first().is_some_and(|first| {
                        first.is_present() && evidence.iter().all(|item| item == first)
                    })
                    && !manifest.settings.entries().iter().any(|entry| {
                        matches!(
                            entry.key.as_str(),
                            "dynamic_range" | "highlight_tone" | "shadow_tone"
                        )
                    })
            }
        }
    }
}

/// The controls of the named snapshot, by source category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingReach {
    /// Look-affecting controls the schema maps from a makernote tag.
    pub mapped: Vec<ControlKey>,
    /// Look-affecting controls the schema maps from no tag.
    pub unmapped: Vec<ControlKey>,
    /// Spatial controls, which a deferred batch must still source.
    pub spatial: Vec<ControlKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingsSourceError {
    #[error("control `{key}` has no value; declare it")]
    MissingLookAffectingControl { key: ControlKey },
    #[error("control `{key}` is reproduced but its snapshot maps no tag for it")]
    ReproducedWithoutMapping { key: ControlKey },
}

/// A batch whose intent disagrees with its images' render tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum IntentError {
    #[error("image {index} carries a render tag but the batch intent is not card")]
    TaggedImageNeedsCard { index: usize },
    #[error("image {index} carries a render tag in a user-declared card batch")]
    UserDeclaredWithTag { index: usize },
    #[error("image {index} render tag does not match the batch card declaration")]
    CardTagMismatch { index: usize },
    #[error(
        "image {index} carries a malformed render tag; declare card intent with its firmware or exclude it"
    )]
    MalformedCardTag { index: usize },
    #[error("a tagged card batch has no image carrying its render tag")]
    MissingCardTag,
}

/// A batch whose signed render classification and authorization disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RenderClassError {
    #[error("a monochrome batch needs an explicit monochrome authorization")]
    MissingAuthorization,
    #[error("a colour batch carries a monochrome authorization")]
    UnexpectedAuthorization,
}

/// Rejects settings the named snapshot cannot support. A colour card render
/// (`card`) is exempt from covering every applicable control.
pub fn validate_setting_sources(
    settings: &ControlSettings,
    card: bool,
    render_class: RenderClass,
    reach: &SettingReach,
) -> Result<(), SettingsSourceError> {
    for entry in settings.entries() {
        if entry.source == SettingSource::Reproduced && reach.unmapped.contains(&entry.key) {
            return Err(SettingsSourceError::ReproducedWithoutMapping {
                key: entry.key.clone(),
            });
        }
    }
    if card && render_class == RenderClass::Colour {
        return Ok(());
    }
    let spatial = if render_class == RenderClass::Monochrome {
        reach.spatial.as_slice()
    } else {
        &[]
    };
    for key in reach.mapped.iter().chain(&reach.unmapped).chain(spatial) {
        if settings.get(key).is_none() {
            return Err(SettingsSourceError::MissingLookAffectingControl { key: key.clone() });
        }
    }
    Ok(())
}

impl BatchManifest {
    pub fn validate_render_class(&self) -> Result<(), RenderClassError> {
        match (self.render_class, self.monochrome_authorization) {
            (RenderClass::Monochrome, None) => Err(RenderClassError::MissingAuthorization),
            (RenderClass::Colour, Some(_)) => Err(RenderClassError::UnexpectedAuthorization),
            (RenderClass::Colour, None) | (RenderClass::Monochrome, Some(_)) => Ok(()),
        }
    }

    /// Rejects settings the named snapshot cannot support. A colour card
    /// render (`card`) is exempt from covering every applicable control.
    pub fn validate_setting_sources(
        &self,
        reach: &SettingReach,
    ) -> Result<(), SettingsSourceError> {
        validate_setting_sources(
            &self.settings,
            matches!(self.intent, Intent::Card(_)),
            self.render_class,
            reach,
        )
    }

    /// Rejects a batch whose render tags and card declaration disagree
    /// ([docs/07 §4](../../../docs/07-contribution.md)).
    pub fn validate_intent(&self) -> Result<(), IntentError> {
        match &self.intent {
            Intent::Card(CardDeclaration::Tagged(expected)) => {
                let mut found = false;
                for (index, image) in self.images.iter().enumerate() {
                    if image.meta.render_tag_malformed {
                        return Err(IntentError::MalformedCardTag { index });
                    }
                    if let Some(tag) = &image.meta.render_tag {
                        found = true;
                        if tag != expected {
                            return Err(IntentError::CardTagMismatch { index });
                        }
                    }
                }
                if !found {
                    return Err(IntentError::MissingCardTag);
                }
            }
            Intent::Card(CardDeclaration::UserDeclared { .. }) => {
                if let Some(index) = self
                    .images
                    .iter()
                    .position(|image| image.meta.render_tag.is_some())
                {
                    return Err(IntentError::UserDeclaredWithTag { index });
                }
            }
            Intent::Native | Intent::Recipe { .. } => {
                if let Some(index) = self
                    .images
                    .iter()
                    .position(|image| image.meta.render_tag.is_some())
                {
                    return Err(IntentError::TaggedImageNeedsCard { index });
                }
                if let Some(index) = self
                    .images
                    .iter()
                    .position(|image| image.meta.render_tag_malformed)
                {
                    return Err(IntentError::MalformedCardTag { index });
                }
            }
        }
        Ok(())
    }
}

/// The bytes whose SHA-256 is the manifest hash and which the envelope carries.
pub fn canonical_manifest_bytes(manifest: &BatchManifest) -> Vec<u8> {
    postcard::to_allocvec(manifest).expect("a manifest has no unserializable value")
}

/// Version 5 bytes remain unchanged; version 6 appends a versioned typed extension.
pub fn canonical_manifest_bytes_for(
    manifest: &BatchManifest,
    pending_mode: Option<&PendingMode>,
) -> Vec<u8> {
    let mut bytes = canonical_manifest_bytes(manifest);
    if let Some(mode) = pending_mode {
        bytes.extend(
            postcard::to_allocvec(&(crate::VERSION_V6, mode))
                .expect("a pending mode has no unserializable value"),
        );
    }
    bytes
}

pub fn manifest_hash(manifest: &BatchManifest) -> ManifestHash {
    manifest_hash_bytes(&canonical_manifest_bytes(manifest))
}

pub fn manifest_hash_bytes(manifest_bytes: &[u8]) -> ManifestHash {
    let digest = Sha256::digest(manifest_bytes);
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&digest);
    ManifestHash::from_bytes(bytes)
}
