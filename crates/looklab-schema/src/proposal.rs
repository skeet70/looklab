// SPDX-License-Identifier: AGPL-3.0-or-later
//! Proposal payloads, evidence and the validator the browser form and CI share.

use core::fmt;
use std::str::FromStr;

use serde::Deserialize;
use serde::Serialize;

use crate::body::{Body, MappingStatus, validate_body};
use crate::control::{Control, ControlType};
use crate::error::{ErrorKind, ValidationError};
use crate::ids::{BodyId, IdError, LookId, MakernoteTag, ProposalRef, SimKey};
use crate::interface::{InterfaceProfile, validate_interface_profile};
use crate::rational::Rational;
use crate::schema::{
    ControlSchema, FirmwareVersion, Makernote, MakernoteValue, NativeSim, validate_control_schema,
};
use crate::summary::{ProposalSummary, summarize};

const MAX_NAME_CHARS: usize = 200;
const MAX_ATTRIBUTION_CHARS: usize = 500;
const MAX_JUSTIFICATION_CHARS: usize = 2000;
const MAX_TAGS_PER_CONFIRMATION: usize = 32;

pub const MAX_FIXTURE_BYTES: u64 = 64 * 1024 * 1024;
pub const FIXTURE_UPLOAD_MAGIC: &[u8] = b"looklab-fixture-1";
pub const LUT_UPLOAD_MAGIC: &[u8] = b"looklab-proposal-lut-1";
pub const MAX_LUT_BYTES: u64 = 16 * 1024 * 1024;
/// Pending LUT bytes across proposals.
pub const MAX_CREDENTIAL_LUT_BYTES: u64 = 64 * 1024 * 1024;
/// The fixed neutral baseline Look; a custom look may not publish under this link.
pub const RESERVED_LUT_LOOK_SLUG: &str = "looklab-neutral-srgb-v1";
pub const FIXTURE_UPLOAD_HEADER_MAX: usize = 16 * 1024;

/// Makernote tags a confirmation may carry.
pub const CONFIRMATION_TAGS: [&str; 15] = [
    "FilmMode",
    "DynamicRange",
    "DynamicRangeSetting",
    "DevelopmentDynamicRange",
    "GrainSize",
    "GrainRoughness",
    "ColorChromeEffect",
    "ColorChromeFxBlue",
    "BWAdjustment",
    "BWMagentaGreen",
    "WhiteBalance",
    "WhiteBalanceFineTune",
    "HighlightTone",
    "ShadowTone",
    "NoiseReduction",
];

/// The kinds in docs/03 §1, in moderation order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalKind {
    Body,
    SchemaChange,
    Mapping,
    InterfaceProfile,
    LutLook,
    EpochSplit,
    EpochRange,
    LookSplit,
    GateOverride,
}

impl ProposalKind {
    pub const ALL: [Self; 9] = [
        Self::Body,
        Self::SchemaChange,
        Self::Mapping,
        Self::InterfaceProfile,
        Self::LutLook,
        Self::EpochSplit,
        Self::EpochRange,
        Self::LookSplit,
        Self::GateOverride,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Body => "body",
            Self::SchemaChange => "schema_change",
            Self::Mapping => "mapping",
            Self::InterfaceProfile => "interface_profile",
            Self::LutLook => "lut_look",
            Self::EpochSplit => "epoch_split",
            Self::EpochRange => "epoch_range",
            Self::LookSplit => "look_split",
            Self::GateOverride => "gate_override",
        }
    }

    /// The menu wording the proposal form uses.
    pub const fn menu_label(self) -> &'static str {
        match self {
            Self::Body => "New camera body",
            Self::SchemaChange => "Control schema change",
            Self::Mapping => "Film simulation mapping",
            Self::InterfaceProfile => "Software interface profile",
            Self::LutLook => "LUT-defined look",
            Self::EpochSplit => "Firmware epoch split",
            Self::EpochRange => "Firmware range extension",
            Self::LookSplit => "Look split",
            Self::GateOverride => "Release gate override",
        }
    }

    pub const fn publicly_submittable(self) -> bool {
        matches!(
            self,
            Self::Body
                | Self::SchemaChange
                | Self::Mapping
                | Self::InterfaceProfile
                | Self::LutLook
        )
    }

    /// Whether an approval adds a document to the community data snapshot.
    pub const fn contributes_document(self) -> bool {
        matches!(
            self,
            Self::Body
                | Self::SchemaChange
                | Self::Mapping
                | Self::InterfaceProfile
                | Self::EpochRange
        )
    }
}

impl fmt::Display for ProposalKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProposalKind {
    type Err = ValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == value)
            .ok_or_else(|| {
                ValidationError::new(
                    "kind",
                    ErrorKind::InvalidValue {
                        expected: "a known proposal kind",
                    },
                )
            })
    }
}

/// The canonical JSON signed for a proposal submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ProposalSigningBody<'a> {
    pub kind: ProposalKind,
    pub payload: &'a str,
    pub fixtures: &'a [FixtureDonation],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidatedPayload {
    Body(Body),
    SchemaChange(ControlSchema),
    Mapping(MappingProposal),
    InterfaceProfile(InterfaceProfile),
    LutLook(LutLookProposal),
    EpochSplit(EpochSplitProposal),
    EpochRange(EpochRangeProposal),
    LookSplit(LookSplitProposal),
    GateOverride(GateOverrideProposal),
}

impl ValidatedPayload {
    pub const fn kind(&self) -> ProposalKind {
        match self {
            Self::Body(_) => ProposalKind::Body,
            Self::SchemaChange(_) => ProposalKind::SchemaChange,
            Self::Mapping(_) => ProposalKind::Mapping,
            Self::InterfaceProfile(_) => ProposalKind::InterfaceProfile,
            Self::LutLook(_) => ProposalKind::LutLook,
            Self::EpochSplit(_) => ProposalKind::EpochSplit,
            Self::EpochRange(_) => ProposalKind::EpochRange,
            Self::LookSplit(_) => ProposalKind::LookSplit,
            Self::GateOverride(_) => ProposalKind::GateOverride,
        }
    }

    pub const fn confirmation(&self) -> ProposalConfirmation {
        match self {
            Self::Body(body) if matches!(body.kind, crate::BodyKind::Camera) => {
                ProposalConfirmation::CameraMenu
            }
            Self::SchemaChange(_) | Self::Mapping(_) => ProposalConfirmation::CameraMenu,
            _ => ProposalConfirmation::Unavailable,
        }
    }

    pub fn has_experimental_labels(&self) -> bool {
        match self {
            Self::Mapping(mapping) => {
                experimental_label(mapping.sim_key.as_str())
                    && experimental_label(mapping.look.as_str())
                    && experimental_label(mapping.makernote.tag.as_str())
                    && experimental_label(mapping.firmware_from.as_str())
                    && mapping
                        .firmware_to
                        .as_ref()
                        .is_none_or(|version| experimental_label(version.as_str()))
            }
            Self::SchemaChange(schema) => schema.epochs.iter().all(|epoch| {
                experimental_label(epoch.firmware.from.as_str())
                    && experimental_label(epoch.firmware.to.as_str())
                    && epoch.native_sims.iter().all(|sim| {
                        experimental_label(sim.key.as_str())
                            && experimental_label(sim.look.as_str())
                            && experimental_label(sim.makernote.tag.as_str())
                    })
                    && epoch
                        .exposure_modes
                        .iter()
                        .all(|mode| experimental_label(mode.key.as_str()))
                    && epoch
                        .solve_plan
                        .iter()
                        .all(|step| experimental_label(step.stage.as_str()))
                    && epoch.monochrome.iter().all(|mono| {
                        mono.families
                            .iter()
                            .chain(&mono.filter)
                            .chain(&mono.toning)
                            .all(|look| experimental_label(look.as_str()))
                    })
                    && epoch.controls.iter().all(|control| {
                        experimental_label(control.key.as_str())
                            && control
                                .values
                                .iter()
                                .flatten()
                                .all(|value| experimental_label(value.as_str()))
                            && control.constraints.iter().all(|constraints| {
                                constraints
                                    .min_iso
                                    .keys()
                                    .all(|value| experimental_label(value.as_str()))
                            })
                            && match &control.tolerated {
                                Some(crate::Tolerated::Values(values)) => {
                                    values.iter().all(|value| match value {
                                        crate::ScalarValue::Text(label) => {
                                            experimental_label(label)
                                        }
                                        crate::ScalarValue::Number(_)
                                        | crate::ScalarValue::Bool(_) => true,
                                    })
                                }
                                Some(crate::Tolerated::Any) | None => true,
                            }
                            && match &control.scope {
                                crate::ControlScope::All => true,
                                crate::ControlScope::Families(looks) => {
                                    looks.iter().all(|look| experimental_label(look.as_str()))
                                }
                            }
                    })
            }),
            _ => false,
        }
    }

    pub fn summary(&self) -> ProposalSummary {
        summarize(self)
    }
}

fn experimental_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 40
        && !value.contains("://")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b" ._+-/".contains(&byte))
        && !value
            .as_bytes()
            .windows(4)
            .any(|bytes| bytes.eq_ignore_ascii_case(b"www."))
}

/// Validates a payload; the browser form and CI both call this.
///
/// # Errors
/// Every rule violation in the payload, as paths into the payload YAML.
pub fn validate_proposal(
    kind: ProposalKind,
    payload: &str,
) -> Result<ValidatedPayload, Vec<ValidationError>> {
    crate::yaml::check(payload)?;
    match kind {
        ProposalKind::Body => validate_body(payload).map(ValidatedPayload::Body),
        ProposalKind::SchemaChange => {
            validate_control_schema(payload).map(ValidatedPayload::SchemaChange)
        }
        ProposalKind::InterfaceProfile => {
            validate_interface_profile(payload).map(ValidatedPayload::InterfaceProfile)
        }
        ProposalKind::Mapping => structured(payload).and_then(|proposal: MappingProposal| {
            proposal.validate()?;
            Ok(ValidatedPayload::Mapping(proposal))
        }),
        ProposalKind::LutLook => structured(payload).and_then(|proposal: LutLookProposal| {
            proposal.validate()?;
            Ok(ValidatedPayload::LutLook(proposal))
        }),
        ProposalKind::EpochSplit => structured(payload).and_then(|proposal: EpochSplitProposal| {
            proposal.validate()?;
            Ok(ValidatedPayload::EpochSplit(proposal))
        }),
        ProposalKind::EpochRange => structured(payload).and_then(|proposal: EpochRangeProposal| {
            proposal.validate()?;
            Ok(ValidatedPayload::EpochRange(proposal))
        }),
        ProposalKind::LookSplit => structured(payload).and_then(|proposal: LookSplitProposal| {
            proposal.validate()?;
            Ok(ValidatedPayload::LookSplit(proposal))
        }),
        ProposalKind::GateOverride => {
            structured(payload).and_then(|proposal: GateOverrideProposal| {
                proposal.validate()?;
                Ok(ValidatedPayload::GateOverride(proposal))
            })
        }
    }
}

fn structured<T: serde::de::DeserializeOwned>(payload: &str) -> Result<T, Vec<ValidationError>> {
    serde_norway::from_str(payload).map_err(ValidationError::syntax)
}

/// # Errors
/// A payload the YAML serializer rejects.
pub fn encode_proposal<T: Serialize>(payload: &T) -> Result<String, Vec<ValidationError>> {
    serde_norway::to_string(payload).map_err(ValidationError::syntax)
}

fn invalid(path: &str, expected: &'static str) -> Vec<ValidationError> {
    vec![ValidationError::new(
        path,
        ErrorKind::InvalidValue { expected },
    )]
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MappingProposal {
    pub body: BodyId,
    pub epoch: u32,
    pub sim_key: SimKey,
    pub look: LookId,
    pub firmware_from: FirmwareVersion,
    #[serde(default)]
    pub firmware_to: Option<FirmwareVersion>,
    pub makernote: Makernote,
    /// The sim renders a monochrome image; the fit has no B&W Look kind.
    #[serde(default)]
    pub monochrome: bool,
}

impl MappingProposal {
    /// # Errors
    /// An epoch below 1, or a firmware range whose end precedes its start.
    pub fn validate(&self) -> Result<(), Vec<ValidationError>> {
        let mut errors = Vec::new();
        if self.epoch == 0 {
            errors.extend(invalid("epoch", "an epoch ordinal of at least 1"));
        }
        if self.sim_key.as_str() == crate::UNRESOLVED_SIM_WIRE {
            errors.extend(invalid(
                "sim_key",
                "a simulation key other than the reserved unresolved upload value",
            ));
        }
        if let Some(to) = &self.firmware_to
            && *to < self.firmware_from
        {
            errors.extend(invalid(
                "firmware_to",
                "a version at or above firmware_from",
            ));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    pub fn native_sim(&self) -> NativeSim {
        NativeSim {
            key: self.sim_key.clone(),
            look: self.look.clone(),
            makernote: self.makernote.clone(),
            monochrome: self.monochrome,
        }
    }
}

pub fn mapping_status_supported(body: &Body, fixtures: &[FixtureDonation]) -> bool {
    body.mapping_status == MappingStatus::Provisional
        || fixtures
            .iter()
            .any(|fixture| body.matches_fixture(&fixture.make, &fixture.model))
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LutLookProposal {
    pub look: LookId,
    pub name: String,
    pub license: LicenseDeclaration,
    pub attribution: String,
    pub lut: LutFile,
    pub encoding: LutEncoding,
    #[serde(default)]
    pub emulates: Option<LutEmulationDecl>,
}

/// A `.cube` file the submitter uploaded before this proposal.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LutFile {
    pub file: String,
    pub sha256: Sha256Hex,
    pub size: u64,
}

impl LutFile {
    /// # Errors
    /// A path-free `.cube` name, or a size outside the 16 MiB cap.
    pub fn validate(&self) -> Result<(), Vec<ValidationError>> {
        let mut errors = Vec::new();
        if FixtureFileName::parse(&self.file).is_err() || !self.file.ends_with(".cube") {
            errors.extend(invalid("file", "a plain .cube file name"));
        }
        if self.size == 0 || self.size > MAX_LUT_BYTES {
            errors.extend(invalid("size", "a size between 1 byte and 16 MiB"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// The declared input encoding of a custom-look LUT.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum LutEncoding {
    Flog2Fgamut,
    Display { base: LutBase },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    #[error("the name is empty")]
    Empty,
    #[error("the name exceeds {max} characters")]
    TooLong { max: usize },
}

macro_rules! name_newtype {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
        #[serde(try_from = "String")]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, NameError> {
                let mut value = value.into();
                value.truncate(value.trim_end().len());
                let leading = value.len() - value.trim_start().len();
                drop(value.drain(..leading));
                if value.is_empty() {
                    return Err(NameError::Empty);
                }
                if value.chars().count() > MAX_NAME_CHARS {
                    return Err(NameError::TooLong {
                        max: MAX_NAME_CHARS,
                    });
                }
                Ok(Self(value))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = NameError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl core::fmt::Display for $name {
            fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

name_newtype!(MakerName);
name_newtype!(RenderingName);

/// The rendering a display-referred LUT expects as its input.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LutBase {
    Look {
        look: LookId,
        version: LutLookVersion,
    },
    BodyRealization {
        body: BodyId,
        renderer: LutRenderer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        film_simulation: Option<SimKey>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dynamic_range: Option<LutDynamicRange>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        notes: String,
    },
    FamilyRendering {
        maker: MakerName,
        rendering: RenderingName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dynamic_range: Option<LutDynamicRange>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        notes: String,
    },
}

/// A declared rendering engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LutRenderer {
    #[serde(rename = "x_raw_studio")]
    XRawStudio,
    /// The donor named no rendering engine.
    Unspecified,
}

impl LutRenderer {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::XRawStudio => "x_raw_studio",
            Self::Unspecified => "unspecified",
        }
    }
}

/// A declared dynamic-range setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LutDynamicRange {
    Dr100,
    Dr200,
    Dr400,
}

impl LutDynamicRange {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dr100 => "dr100",
            Self::Dr200 => "dr200",
            Self::Dr400 => "dr400",
        }
    }
}

impl core::fmt::Display for LutDynamicRange {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for LutDynamicRange {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "dr100" => Ok(Self::Dr100),
            "dr200" => Ok(Self::Dr200),
            "dr400" => Ok(Self::Dr400),
            _ => Err(()),
        }
    }
}

const MAX_BASE_NOTES_CHARS: usize = 500;

impl LutBase {
    /// # Errors
    /// An invalid Look slug or over-long notes.
    pub fn validate(&self, path: &str) -> Result<(), Vec<ValidationError>> {
        let mut errors = Vec::new();
        match self {
            Self::Look { look, .. } => {
                if crate::ids::validate_slug(look.as_str()).is_err() {
                    errors.extend(invalid(
                        &format!("{path}.look"),
                        "a lowercase slug of at most 64 bytes",
                    ));
                }
            }
            Self::BodyRealization { notes, .. } | Self::FamilyRendering { notes, .. } => {
                if !notes.trim().is_empty() && notes.trim().chars().count() > MAX_BASE_NOTES_CHARS {
                    errors.extend(invalid(&format!("{path}.notes"), "shorter text"));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Look { look, version } => format!("{look}@{version}"),
            Self::BodyRealization {
                body,
                renderer,
                film_simulation,
                dynamic_range,
                ..
            } => {
                let mut text = format!("{body} via {}", renderer.as_str());
                if let Some(sim) = film_simulation {
                    text.push_str(&format!(", {sim}"));
                }
                if let Some(dynamic_range) = dynamic_range {
                    text.push_str(&format!(", {}", dynamic_range.as_str()));
                }
                text
            }
            Self::FamilyRendering {
                maker,
                rendering,
                dynamic_range,
                ..
            } => {
                let mut text = format!("{maker} {rendering}");
                if let Some(dynamic_range) = dynamic_range {
                    text.push_str(&format!(", {}", dynamic_range.as_str()));
                }
                text
            }
        }
    }
}

impl LutEncoding {
    /// # Errors
    /// An invalid declared base.
    pub fn validate(&self) -> Result<(), Vec<ValidationError>> {
        match self {
            Self::Flog2Fgamut => Ok(()),
            Self::Display { base } => base.validate("encoding.base"),
        }
    }
}

/// A published Look version a display-referred LUT names as its base.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct LutLookVersion(String);

impl LutLookVersion {
    /// # Errors
    /// Empty, whitespace-bearing or over-long text.
    pub fn new(value: &str) -> Result<Self, IdError> {
        if value.is_empty() {
            return Err(IdError::Empty);
        }
        if value.chars().any(char::is_whitespace) {
            return Err(IdError::Whitespace);
        }
        if value.len() > 64 {
            return Err(IdError::TooLong {
                len: value.len(),
                max: 64,
            });
        }
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for LutLookVersion {
    type Error = IdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(&value)
    }
}

impl From<LutLookVersion> for String {
    fn from(value: LutLookVersion) -> Self {
        value.0
    }
}

impl core::fmt::Display for LutLookVersion {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// What a custom-look LUT reproduces, when it is not an original grade.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LutEmulationDecl {
    CameraRendering { maker: String, rendering: String },
    FilmStock { name: String },
}

impl LutEmulationDecl {
    fn validate(&self, errors: &mut Vec<ValidationError>) {
        let path = "emulates";
        match self {
            Self::CameraRendering { maker, rendering } => {
                check_text(maker, &format!("{path}.maker"), MAX_NAME_CHARS, errors);
                check_text(
                    rendering,
                    &format!("{path}.rendering"),
                    MAX_NAME_CHARS,
                    errors,
                );
            }
            Self::FilmStock { name } => {
                check_text(name, &format!("{path}.name"), MAX_NAME_CHARS, errors);
            }
        }
    }
}

impl LutLookProposal {
    /// # Errors
    /// Empty or over-long name and attribution, a license declaration that
    /// neither claims the work nor names a source license, or an invalid LUT file.
    pub fn validate(&self) -> Result<(), Vec<ValidationError>> {
        let mut errors = Vec::new();
        check_text(&self.name, "name", MAX_NAME_CHARS, &mut errors);
        check_text(
            &self.attribution,
            "attribution",
            MAX_ATTRIBUTION_CHARS,
            &mut errors,
        );
        errors.extend(self.license.validate());
        if crate::ids::validate_slug(self.look.as_str()).is_err() {
            errors.extend(invalid("look", "a lowercase slug of at most 64 bytes"));
        }
        if self.look.as_str() == RESERVED_LUT_LOOK_SLUG {
            errors.extend(invalid(
                "look",
                "a name other than the reserved neutral baseline",
            ));
        }
        if let Err(lut) = self.lut.validate() {
            errors.extend(lut);
        }
        if let Some(emulates) = &self.emulates {
            emulates.validate(&mut errors);
        }
        if let Err(encoding) = self.encoding.validate() {
            errors.extend(encoding);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// Exactly one of "this is my work" and a named source license.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LicenseDeclaration {
    #[serde(default)]
    pub own_work: bool,
    #[serde(default)]
    pub source_license: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
}

pub const DATA_LICENSE: &str = "CC0-1.0";

impl LicenseDeclaration {
    /// # Errors
    /// No declaration, both declarations, an empty source license, or a source
    /// URL without a source license.
    pub fn validate(&self) -> Vec<ValidationError> {
        let mut errors = Vec::new();
        match (&self.source_license, self.own_work) {
            (Some(_), true) => errors.extend(invalid(
                "license",
                "either own_work or source_license, not both",
            )),
            (Some(source), false) => check_text(source, "license.source_license", 200, &mut errors),
            (None, true) => {}
            (None, false) => errors.extend(invalid(
                "license",
                "own_work: true or a named source_license",
            )),
        }
        if self.source_url.is_some() && self.source_license.is_none() {
            errors.extend(invalid(
                "license.source_url",
                "a source_license alongside the source URL",
            ));
        }
        errors
    }

    pub fn describe(&self) -> String {
        match (&self.source_license, self.own_work) {
            (Some(source), _) => format!("licensed for redistribution under {source}"),
            (None, _) => "the submitter's own work".to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EpochSplitProposal {
    pub body: BodyId,
    pub from_epoch: u32,
    pub new_epoch: u32,
    pub split_at: FirmwareVersion,
}

impl EpochSplitProposal {
    /// # Errors
    /// An epoch below 1, or a new epoch equal to the one it splits.
    pub fn validate(&self) -> Result<(), Vec<ValidationError>> {
        let mut errors = Vec::new();
        if self.from_epoch == 0 {
            errors.extend(invalid("from_epoch", "an epoch ordinal of at least 1"));
        }
        if self.new_epoch == 0 {
            errors.extend(invalid("new_epoch", "an epoch ordinal of at least 1"));
        }
        if self.new_epoch == self.from_epoch {
            errors.extend(invalid("new_epoch", "an epoch other than from_epoch"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// The system-filed extension of one epoch's declared firmware range to cover versions placed in
/// it provisionally (docs/03, epoch map). Approval rewrites the range; rejection splits those
/// versions into their own epoch.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EpochRangeProposal {
    pub body: BodyId,
    pub epoch: u32,
    pub firmware_from: FirmwareVersion,
    pub firmware_to: FirmwareVersion,
}

impl EpochRangeProposal {
    /// # Errors
    /// An epoch below 1, or a range whose end precedes its start.
    pub fn validate(&self) -> Result<(), Vec<ValidationError>> {
        let mut errors = Vec::new();
        if self.epoch == 0 {
            errors.extend(invalid("epoch", "an epoch ordinal of at least 1"));
        }
        if self.firmware_to < self.firmware_from {
            errors.extend(invalid(
                "firmware_to",
                "a version at or above firmware_from",
            ));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LookSplitProposal {
    pub look: LookId,
    pub new_look: LookId,
    pub name: String,
}

impl LookSplitProposal {
    /// # Errors
    /// An empty name, or a new look id equal to the source.
    pub fn validate(&self) -> Result<(), Vec<ValidationError>> {
        let mut errors = Vec::new();
        check_text(&self.name, "name", MAX_NAME_CHARS, &mut errors);
        if self.new_look == self.look {
            errors.extend(invalid("new_look", "a look other than look"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GateOverrideProposal {
    pub look: LookId,
    pub version: u32,
    pub justification: String,
}

impl GateOverrideProposal {
    /// # Errors
    /// Version 0, or an empty justification.
    pub fn validate(&self) -> Result<(), Vec<ValidationError>> {
        let mut errors = Vec::new();
        if self.version == 0 {
            errors.extend(invalid("version", "a version of at least 1"));
        }
        check_text(
            &self.justification,
            "justification",
            MAX_JUSTIFICATION_CHARS,
            &mut errors,
        );
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

fn check_text(value: &str, path: &str, max: usize, errors: &mut Vec<ValidationError>) {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        errors.extend(invalid(path, "non-empty text"));
    } else if trimmed.chars().count() > max {
        errors.extend(invalid(path, "shorter text"));
    }
}

/// Parsed, whitelisted makernote values from one confirmer's file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabeledTag {
    pub tag: MakernoteTag,
    pub value: MakernoteValue,
    /// The menu answer the confirmer gave for this file.
    pub label: SimKey,
}

/// # Errors
/// No tags, more than 32 tags, a repeated tag, or a tag outside
/// [`CONFIRMATION_TAGS`].
pub fn validate_confirmation(tags: &[LabeledTag]) -> Result<(), Vec<ValidationError>> {
    let mut errors = Vec::new();
    if tags.is_empty() {
        errors.extend(invalid("tags", "at least one parsed tag value"));
    }
    if tags.len() > MAX_TAGS_PER_CONFIRMATION {
        errors.extend(invalid("tags", "at most 32 tag values"));
    }
    let mut seen = std::collections::HashSet::new();
    for (index, labeled) in tags.iter().enumerate() {
        if !CONFIRMATION_TAGS.contains(&labeled.tag.as_str()) {
            errors.extend(invalid(
                &format!("tags[{index}].tag"),
                "a whitelisted makernote tag",
            ));
        }
        if !seen.insert(labeled.tag.as_str()) {
            errors.extend(vec![ValidationError::new(
                format!("tags[{index}].tag"),
                ErrorKind::DuplicateKey {
                    key: labeled.tag.to_string(),
                },
            )]);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Evidence {
    Confirmation {
        #[serde(default)]
        author: Option<String>,
        tags: Vec<LabeledTag>,
        recorded_at: String,
    },
    Fixture {
        donation: FixtureDonation,
    },
    /// A worker's split or gate report.
    Worker {
        summary: String,
        #[serde(default)]
        reference: Option<String>,
    },
    /// The firmware versions outside the declared ranges that a system `epoch_range` proposal
    /// covers, each placed in the proposal's epoch provisionally (docs/03, epoch map).
    ProvisionalFirmware {
        versions: Vec<crate::schema::FirmwareVersion>,
    },
    /// A manufacturer document bearing on the proposal, from the camera's documentation record.
    Documentation {
        title: String,
        url: String,
        #[serde(default)]
        edition: Option<String>,
        firmware_scope: String,
    },
}

/// Where a published fixture is stored, written as `committed` in
/// `fixtures/manifest.toml`: `true` = plain git, `"lfs"` = Git LFS, `false` = fetch-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Placement {
    Git,
    #[default]
    Fetch,
    Lfs,
}

impl Placement {
    /// The `committed` value in `fixtures/manifest.toml`.
    const fn toml_value(self) -> &'static str {
        match self {
            Self::Git => "true",
            Self::Fetch => "false",
            Self::Lfs => "\"lfs\"",
        }
    }

    /// Relative path of a published fixture's bytes inside a snapshot.
    pub fn snapshot_path(self, file: FixtureFileName<'_>) -> Option<String> {
        match self {
            Self::Git => Some(format!("fixtures/{}", file.as_str())),
            Self::Lfs => Some(format!("fixtures/donated/{}", file.as_str())),
            Self::Fetch => None,
        }
    }
}

impl Serialize for Placement {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Git => serializer.serialize_bool(true),
            Self::Fetch => serializer.serialize_bool(false),
            Self::Lfs => serializer.serialize_str("lfs"),
        }
    }
}

impl<'de> Deserialize<'de> for Placement {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PlacementVisitor;

        impl serde::de::Visitor<'_> for PlacementVisitor {
            type Value = Placement;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("true, false or \"lfs\"")
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Placement, E> {
                Ok(if value {
                    Placement::Git
                } else {
                    Placement::Fetch
                })
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Placement, E> {
                match value {
                    "lfs" => Ok(Placement::Lfs),
                    other => Err(E::invalid_value(serde::de::Unexpected::Str(other), &self)),
                }
            }
        }

        deserializer.deserialize_any(PlacementVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureDonation {
    pub file: String,
    pub description: String,
    pub make: String,
    pub model: String,
    pub sha256: Sha256Hex,
    pub size: u64,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub donator: Option<String>,
    pub donated_on: Date,
    pub license: FixtureLicense,
    #[serde(default, rename = "committed")]
    pub placement: Placement,
}

impl FixtureDonation {
    /// # Errors
    /// A file name that could escape the fixtures directory, empty or over-long
    /// descriptions, a size over the per-file upload cap, an unbound `source`,
    /// or a non-HTTPS source URL.
    pub fn validate(&self) -> Result<(), Vec<ValidationError>> {
        let mut errors = Vec::new();
        if FixtureFileName::parse(&self.file).is_err() {
            errors.extend(invalid("file", "a plain file name"));
        }
        check_text(&self.description, "description", 200, &mut errors);
        check_text(&self.make, "make", MAX_NAME_CHARS, &mut errors);
        check_text(&self.model, "model", MAX_NAME_CHARS, &mut errors);
        if self.size == 0 || self.size > MAX_FIXTURE_BYTES {
            errors.extend(invalid("size", "a size between 1 byte and 64 MiB"));
        }
        match (&self.source_url, &self.source) {
            (Some(_), Some(_)) => {
                errors.extend(invalid("source", "either source_url or source, not both"))
            }
            (None, None) if self.placement == Placement::Fetch => errors.extend(invalid(
                "source",
                "an uploaded source or an https URL for a fetch-only fixture",
            )),
            _ => {}
        }
        if self.placement != Placement::Fetch && self.source.is_some() {
            errors.extend(invalid(
                "source",
                "a blob source only before the donation is published",
            ));
        }
        if let Some(source) = &self.source
            && source != &fixture_source(self.sha256)
        {
            errors.extend(invalid(
                "source",
                "`sha256:` followed by this file's digest",
            ));
        }
        match &self.source_url {
            Some(url) if !url.starts_with("https://") => {
                errors.extend(invalid("source_url", "an https URL"));
            }
            _ => {}
        }
        if let Some(donator) = &self.donator {
            check_text(donator, "donator", MAX_NAME_CHARS, &mut errors);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// The consent sentence recorded in `fixtures/manifest.toml`.
    pub fn consent(&self) -> String {
        match &self.donator {
            Some(donator) => format!(
                "Donated by {donator} on {} under {}",
                self.donated_on.as_str(),
                self.license.as_str()
            ),
            None => format!(
                "Donated on {} under {}",
                self.donated_on.as_str(),
                self.license.as_str()
            ),
        }
    }
}

/// The `source` string a donation carries before its file is published.
pub fn fixture_source(sha256: Sha256Hex) -> String {
    format!("sha256:{}", sha256.to_hex())
}

/// A fixture file name: one path-free ASCII name with an extension, at most 128 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FixtureFileName<'a>(&'a str);

impl<'a> FixtureFileName<'a> {
    /// # Errors
    /// Empty, over 128 bytes, a path separator, `..`, a non-graphic byte, or no extension.
    pub fn parse(value: &'a str) -> Result<Self, FixtureNameError> {
        if value.is_empty()
            || value.len() > 128
            || value.contains('/')
            || value.contains('\\')
            || value.contains("..")
            || !value.bytes().all(|byte| byte.is_ascii_graphic())
            || !value.contains('.')
        {
            return Err(FixtureNameError);
        }
        Ok(Self(value))
    }

    pub const fn as_str(self) -> &'a str {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected a plain fixture file name")]
pub struct FixtureNameError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureUpload {
    pub file: String,
    pub sha256: Sha256Hex,
    pub size: u64,
}

impl FixtureUpload {
    /// # Errors
    /// Rejects a plain file name, or a size outside the 64 MiB cap.
    pub fn validate(&self) -> Result<(), Vec<ValidationError>> {
        let mut errors = Vec::new();
        if FixtureFileName::parse(&self.file).is_err() {
            errors.extend(invalid("file", "a plain file name"));
        }
        if self.size == 0 || self.size > MAX_FIXTURE_BYTES {
            errors.extend(invalid("size", "a size between 1 byte and 64 MiB"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UploadFrameError {
    #[error("the upload frame is malformed")]
    Malformed,
    #[error("the upload header is {0} bytes, over the limit")]
    HeaderTooLarge(usize),
}

/// `magic ‖ u32 header length ‖ header json ‖ file bytes`.
///
/// # Errors
/// An empty or over-long header.
pub fn frame_upload(
    magic: &[u8],
    header: &[u8],
    bytes: &[u8],
) -> Result<Vec<u8>, UploadFrameError> {
    if header.is_empty() {
        return Err(UploadFrameError::Malformed);
    }
    if header.len() > FIXTURE_UPLOAD_HEADER_MAX {
        return Err(UploadFrameError::HeaderTooLarge(header.len()));
    }
    let length =
        u32::try_from(header.len()).map_err(|_| UploadFrameError::HeaderTooLarge(header.len()))?;
    let mut out = Vec::with_capacity(magic.len() + 4 + header.len() + bytes.len());
    out.extend_from_slice(magic);
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(header);
    out.extend_from_slice(bytes);
    Ok(out)
}

/// # Errors
/// A missing magic, an empty or over-long header, or a truncated frame.
pub fn split_upload<'a>(
    magic: &[u8],
    body: &'a [u8],
) -> Result<(&'a [u8], &'a [u8]), UploadFrameError> {
    if body.len() < magic.len() + 4 || &body[..magic.len()] != magic {
        return Err(UploadFrameError::Malformed);
    }
    let length = u32::from_le_bytes(
        body[magic.len()..magic.len() + 4]
            .try_into()
            .map_err(|_| UploadFrameError::Malformed)?,
    ) as usize;
    if length == 0 {
        return Err(UploadFrameError::Malformed);
    }
    if length > FIXTURE_UPLOAD_HEADER_MAX {
        return Err(UploadFrameError::HeaderTooLarge(length));
    }
    let start = magic.len() + 4;
    let end = start
        .checked_add(length)
        .ok_or(UploadFrameError::Malformed)?;
    if body.len() < end {
        return Err(UploadFrameError::Malformed);
    }
    Ok((&body[start..end], &body[end..]))
}

/// # Errors
/// An empty or over-long header.
pub fn frame_fixture_upload(header: &[u8], bytes: &[u8]) -> Result<Vec<u8>, UploadFrameError> {
    frame_upload(FIXTURE_UPLOAD_MAGIC, header, bytes)
}

/// # Errors
/// A missing magic, an empty or over-long header, or a truncated frame.
pub fn split_fixture_upload(body: &[u8]) -> Result<(&[u8], &[u8]), UploadFrameError> {
    split_upload(FIXTURE_UPLOAD_MAGIC, body)
}

/// # Errors
/// An empty or over-long header.
pub fn frame_lut_proposal(header: &[u8], bytes: &[u8]) -> Result<Vec<u8>, UploadFrameError> {
    frame_upload(LUT_UPLOAD_MAGIC, header, bytes)
}

/// # Errors
/// A missing magic, an empty or over-long header, or a truncated frame.
pub fn split_lut_proposal(body: &[u8]) -> Result<(&[u8], &[u8]), UploadFrameError> {
    split_upload(LUT_UPLOAD_MAGIC, body)
}

/// A lowercase SHA-256 digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Sha256Hex([u8; 32]);

impl Sha256Hex {
    /// # Errors
    /// Anything but exactly 64 lowercase hex characters.
    pub fn parse(value: &str) -> Result<Self, Sha256Error> {
        if value.len() != 64 {
            return Err(Sha256Error);
        }
        let mut bytes = [0u8; 32];
        for (index, slot) in bytes.iter_mut().enumerate() {
            let high = hex_nibble(value.as_bytes()[index * 2])?;
            let low = hex_nibble(value.as_bytes()[index * 2 + 1])?;
            *slot = (high << 4) | low;
        }
        Ok(Self(bytes))
    }

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn to_hex(self) -> String {
        let mut out = String::with_capacity(64);
        for byte in self.0 {
            out.push_str(&format!("{byte:02x}"));
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected 64 lowercase hex characters")]
pub struct Sha256Error;

fn hex_nibble(byte: u8) -> Result<u8, Sha256Error> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(Sha256Error),
    }
}

impl fmt::Display for Sha256Hex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl TryFrom<String> for Sha256Hex {
    type Error = Sha256Error;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<Sha256Hex> for String {
    fn from(value: Sha256Hex) -> Self {
        value.to_hex()
    }
}

/// A calendar date, `YYYY-MM-DD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Date {
    year: u16,
    month: u8,
    day: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected a calendar date as YYYY-MM-DD")]
pub struct DateError;

impl Date {
    /// # Errors
    /// A malformed date or one that does not exist in the calendar.
    pub fn parse(value: &str) -> Result<Self, DateError> {
        let bytes = value.as_bytes();
        if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
            return Err(DateError);
        }
        let digits = |range: core::ops::Range<usize>| -> Result<u32, DateError> {
            let slice = value.get(range).ok_or(DateError)?;
            if !slice.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(DateError);
            }
            slice.parse().map_err(|_| DateError)
        };
        let year = u16::try_from(digits(0..4)?).map_err(|_| DateError)?;
        let month = u8::try_from(digits(5..7)?).map_err(|_| DateError)?;
        let day = u8::try_from(digits(8..10)?).map_err(|_| DateError)?;
        if !(1..=12).contains(&month) {
            return Err(DateError);
        }
        let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
        let days = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => return Err(DateError),
        };
        if day == 0 || day > days {
            return Err(DateError);
        }
        Ok(Self { year, month, day })
    }

    pub fn as_str(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_str())
    }
}

impl TryFrom<String> for Date {
    type Error = DateError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<Date> for String {
    fn from(value: Date) -> Self {
        value.as_str()
    }
}

/// Fixture files are published under CC0-1.0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FixtureLicense {
    #[serde(rename = "CC0-1.0")]
    Cc0_1_0,
}

impl FixtureLicense {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cc0_1_0 => "CC0-1.0",
        }
    }
}

/// Renders donations as `fixtures/manifest.toml` tables.
pub fn fixture_manifest_toml(donations: &[FixtureDonation]) -> String {
    let mut out = String::from(
        "# Donated by contributors; the consent record is the donation's opt-in.\n\
         # `committed`: true = plain git, \"lfs\" = Git LFS under fixtures/donated/,\n\
         # false = fetched into fixtures/cache/ (gitignored).\n",
    );
    for donation in donations {
        out.push_str("\n[[fixture]]\n");
        out.push_str(&format!("file = {}\n", toml_string(&donation.file)));
        out.push_str(&format!(
            "description = {}\n",
            toml_string(&donation.description)
        ));
        out.push_str(&format!("make = {}\n", toml_string(&donation.make)));
        out.push_str(&format!("model = {}\n", toml_string(&donation.model)));
        out.push_str(&format!(
            "sha256 = {}\n",
            toml_string(&donation.sha256.to_hex())
        ));
        out.push_str(&format!("size = {}\n", donation.size));
        if let Some(url) = &donation.source_url {
            out.push_str(&format!("source_url = {}\n", toml_string(url)));
        }
        if let Some(source) = &donation.source {
            out.push_str(&format!("source = {}\n", toml_string(source)));
        }
        out.push_str(&format!(
            "license = {}\n",
            toml_string(donation.license.as_str())
        ));
        out.push_str(&format!("consent = {}\n", toml_string(&donation.consent())));
        out.push_str(&format!(
            "committed = {}\n",
            donation.placement.toml_value()
        ));
    }
    out
}

fn toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            character if (character as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04X}", character as u32));
            }
            character => out.push(character),
        }
    }
    out.push('"');
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Pending,
    NeedsInfo,
    Approved,
    Rejected,
}

impl ProposalStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::NeedsInfo => "needs_info",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "needs_info" => Some(Self::NeedsInfo),
            "approved" => Some(Self::Approved),
            "rejected" => Some(Self::Rejected),
            _ => None,
        }
    }

    pub const fn is_open(self) -> bool {
        matches!(self, Self::Pending | Self::NeedsInfo)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProposalImportState {
    Queued,
    Running,
    Failed { reason: String },
    Published { look: LookId, version: u32 },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalConfirmation {
    #[default]
    Unavailable,
    CameraMenu,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposalView {
    pub id: ProposalRef,
    pub kind: ProposalKind,
    pub summary: ProposalSummary,
    pub status: ProposalStatus,
    #[serde(default)]
    pub experimental: bool,
    #[serde(default)]
    pub evidence: Vec<Evidence>,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import: Option<ProposalImportState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposalDetailView {
    pub proposal: ProposalView,
    pub confirmation: ProposalConfirmation,
}

impl ProposalDetailView {
    pub const fn can_confirm_camera_menu(&self) -> bool {
        self.proposal.status.is_open()
            && matches!(self.confirmation, ProposalConfirmation::CameraMenu)
    }
}

/// Exact: `0.5` stays `0.5`, never `1/2`.
pub fn menu_value(value: Rational) -> String {
    if value.den == 1 {
        return value.num.to_string();
    }
    decimal_exact(value).unwrap_or_else(|| format!("{}/{}", value.num, value.den))
}

/// A range endpoint, with an explicit `+` on positive values.
pub fn menu_signed(value: Rational) -> String {
    let text = menu_value(value);
    if value.num > 0 {
        format!("+{text}")
    } else {
        text
    }
}

fn decimal_exact(value: Rational) -> Option<String> {
    let den = value.den;
    let places = (1..=9u32).find(|places| 10u64.pow(*places) % den == 0)?;
    let scale = 10i128.pow(places) / den as i128;
    let scaled = (value.num as i128) * scale;
    let sign = if scaled < 0 { "-" } else { "" };
    let magnitude = scaled.unsigned_abs();
    let divisor = 10u128.pow(places);
    let whole = magnitude / divisor;
    let fraction = magnitude % divisor;
    if fraction == 0 {
        return Some(format!("{sign}{whole}"));
    }
    let mut fraction_text = format!("{fraction:0width$}", width = places as usize);
    while fraction_text.ends_with('0') {
        fraction_text.pop();
    }
    Some(format!("{sign}{whole}.{fraction_text}"))
}

/// The step phrase a menu would use, e.g. "half steps".
pub fn step_phrase(step: Rational) -> String {
    let named = [
        (1, 1, "whole steps"),
        (1, 2, "half steps"),
        (1, 3, "third steps"),
        (1, 4, "quarter steps"),
        (1, 6, "sixth steps"),
    ];
    for (num, den, phrase) in named {
        if let Ok(named) = Rational::new(num, den)
            && step == named
        {
            return phrase.to_owned();
        }
    }
    format!("steps of {step}")
}

/// Renders a control's menu-level change, e.g. "Highlight tone goes -2 to +4 in half steps".
pub fn describe_control(control: &Control) -> String {
    let label = crate::summary::menu_label(&control.key);
    match control.kind {
        ControlType::Int | ControlType::Decimal => match (&control.range, &control.step) {
            (Some(range), Some(step)) => format!(
                "{label} goes {} to {} in {}",
                menu_signed(range.min),
                menu_signed(range.max),
                step_phrase(*step)
            ),
            _ => format!("{label} becomes a {}-valued control", control.kind),
        },
        ControlType::Enum => match &control.values {
            Some(values) if !values.is_empty() => {
                let words: Vec<String> = values
                    .iter()
                    .map(|value| value.as_str().replace('_', " "))
                    .collect();
                format!("{label} offers {}", words.join(", "))
            }
            _ => format!("{label} becomes an enum control"),
        },
        ControlType::Bool => format!("{label} toggles on or off"),
    }
}
