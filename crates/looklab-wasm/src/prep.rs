// SPDX-License-Identifier: AGPL-3.0-or-later
//! Postcard requests for the prep module ([docs/03 §2.3](../../../docs/03-data-model.md)).

use looklab_meta::RawSerial;
use looklab_prep::PrepParams;
use looklab_prep_module::{
    BeginPrepareRequest, BuildManifestRequest, BuildManifestResponse, BuildSendManifestRequest,
    BuildSendManifestResponse, EncodeEnvelopeRequest, EncodeEnvelopeResponse, FinishPrepareRequest,
    Function, ManifestImageInput, ModuleError, ObserveJpegRequest, ParseEnvelopeRequest,
    ParseEnvelopeResponse, PowParamsSpec, PrepareRequest, PrepareResponse, PreparedImageView,
    PriorTransformSpec, Response, SampleJpegRequest, SolvePowRequest, SolvePowResponse,
};
use looklab_upload::{
    BlobKind, BodyId, CardDeclaration, Challenge, CommunitySnapshotVersion, ContributionKind,
    ControlEntry, ControlKey, ControlSettings, Intent, Limits, LookSlug, ManifestHash,
    MonochromeAuthorization, Nonce, RenderClass, SettingSource, SimKey, StepIndex,
};

use crate::error::FacadeError;

/// One control in a batch's settings, in any order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlSetting {
    pub key: String,
    pub step: i64,
    pub source: SettingSource,
}

/// Whole-group settings shared by every image of one batch.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupSettings {
    pub kind: ContributionKind,
    pub intent: IntentChoice,
    pub render_class: RenderClass,
    pub monochrome_authorization: Option<MonochromeAuthorization>,
    pub body: String,
    pub firmware: String,
    pub sim: String,
    pub community_snapshot_version: u64,
    pub controls: Vec<ControlSetting>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IntentChoice {
    Native,
    Recipe(String),
    Card(CardDeclaration),
}

impl IntentChoice {
    fn into_intent(self) -> Result<Intent, FacadeError> {
        match self {
            Self::Native => Ok(Intent::Native),
            Self::Recipe(slug) => Ok(Intent::Recipe {
                target_look: LookSlug::new(&slug)
                    .map_err(|error| FacadeError::Id(error.to_string()))?,
            }),
            Self::Card(declaration) => Ok(Intent::Card(declaration)),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PrepSummary {
    pub metadata: looklab_upload::ManifestMetadata,
    pub dr_priority: Option<looklab_meta::DrPriorityEvidence>,
    pub removed: Vec<String>,
    pub rerender_group: Option<[u8; 16]>,
    pub alignment: looklab_prep_module::AlignmentSummary,
    pub blob_len: usize,
}

pub fn summarize(images: &[PreparedImageView]) -> Vec<PrepSummary> {
    images
        .iter()
        .map(|image| PrepSummary {
            metadata: image.metadata.clone(),
            dr_priority: image.dr_priority,
            removed: image.removed.clone(),
            rerender_group: image.rerender_group,
            alignment: image.alignment,
            blob_len: image.blob.len(),
        })
        .collect()
}

pub fn default_pow() -> PowParamsSpec {
    let params = looklab_upload::PowParams::default();
    PowParamsSpec {
        memory_kib: params.memory_kib,
        iterations: params.iterations,
        difficulty_bits_per_image: params.difficulty_bits_per_image,
    }
}

pub fn module_build_id() -> [u8; 32] {
    looklab_prep_module::build_id()
}

pub fn module_fn_id(function: ModuleFunction) -> u32 {
    function.function().id()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleFunction {
    Version,
    Prepare,
    BuildManifest,
    BuildSendManifest,
    EncodeEnvelope,
    SolvePow,
    ParseEnvelope,
    BeginPrepare,
    ObserveJpeg,
    FinishPrepare,
    SampleJpeg,
}

impl ModuleFunction {
    const fn function(self) -> Function {
        match self {
            Self::Version => Function::Version,
            Self::Prepare => Function::Prepare,
            Self::BuildManifest => Function::BuildManifest,
            Self::BuildSendManifest => Function::BuildSendManifest,
            Self::EncodeEnvelope => Function::EncodeEnvelope,
            Self::SolvePow => Function::SolvePow,
            Self::ParseEnvelope => Function::ParseEnvelope,
            Self::BeginPrepare => Function::BeginPrepare,
            Self::ObserveJpeg => Function::ObserveJpeg,
            Self::FinishPrepare => Function::FinishPrepare,
            Self::SampleJpeg => Function::SampleJpeg,
        }
    }
}

pub fn version_request() -> Vec<u8> {
    postcard::to_allocvec(&looklab_prep_module::VersionRequest).expect("unit request is encodable")
}

/// Rejects a malformed reply or a module built from different wire versions.
pub fn check_module_version(bytes: &[u8]) -> Result<(), FacadeError> {
    let version = match decode_reply(bytes)? {
        Response::Version(version) => version,
        other => {
            return Err(FacadeError::Reply(format!(
                "version reply came back as {}",
                response_name(&other)
            )));
        }
    };
    if version.matches_current() {
        return Ok(());
    }
    Err(FacadeError::ModuleVersion {
        found_abi: version.module_abi_version,
        found_prep: version.prep_version,
        expected_abi: looklab_prep_module::MODULE_ABI_VERSION,
        expected_prep: looklab_prep_module::PREP_VERSION,
    })
}

pub fn prepare_request(
    raw: Vec<u8>,
    jpegs: Vec<Vec<u8>>,
    prior_version: u32,
    seed: [u8; 32],
) -> Vec<u8> {
    let request = PrepareRequest {
        raw,
        jpegs,
        prior: PriorTransformSpec::CameraMatrices {
            version: prior_version,
        },
        seed,
        params: PrepParams::default(),
    };
    postcard::to_allocvec(&request).expect("prepare request is encodable")
}

pub fn begin_prepare_request(
    raw: Vec<u8>,
    first_jpeg: Vec<u8>,
    prior_version: u32,
    seed: [u8; 32],
    members: u32,
) -> Vec<u8> {
    postcard::to_allocvec(&BeginPrepareRequest {
        raw,
        first_jpeg,
        prior: PriorTransformSpec::CameraMatrices {
            version: prior_version,
        },
        seed,
        params: PrepParams::default(),
        members,
    })
    .expect("begin prepare request is encodable")
}

pub fn observe_jpeg_request(jpeg: Vec<u8>) -> Vec<u8> {
    postcard::to_allocvec(&ObserveJpegRequest { jpeg }).expect("observe JPEG request is encodable")
}

pub fn finish_prepare_request() -> Vec<u8> {
    postcard::to_allocvec(&FinishPrepareRequest).expect("finish prepare request is encodable")
}

pub fn sample_jpeg_request(index: u32, jpeg: Vec<u8>) -> Vec<u8> {
    postcard::to_allocvec(&SampleJpegRequest { index, jpeg })
        .expect("sample JPEG request is encodable")
}

/// Builds the manifest for the images the module prepared in this batch.
///
/// # Errors
/// Rejects an identifier, a settings list or a nonce that is not canonical.
pub fn build_manifest_request(
    settings: &GroupSettings,
    images: &[PreparedImageView],
    nonce: [u8; 32],
) -> Result<Vec<u8>, FacadeError> {
    let entries = settings
        .controls
        .iter()
        .map(|control| {
            Ok(ControlEntry::new(
                ControlKey::new(&control.key)
                    .map_err(|error| FacadeError::Id(error.to_string()))?,
                StepIndex::new(control.step),
                control.source,
            ))
        })
        .collect::<Result<Vec<_>, FacadeError>>()?;
    let request = BuildManifestRequest {
        kind: settings.kind,
        intent: settings.intent.clone().into_intent()?,
        render_class: settings.render_class,
        monochrome_authorization: settings.monochrome_authorization,
        body: BodyId::new(&settings.body).map_err(|error| FacadeError::Id(error.to_string()))?,
        firmware: looklab_upload::FirmwareVersionString::new(&settings.firmware)
            .map_err(|error| FacadeError::Id(error.to_string()))?,
        sim: SimKey::new(&settings.sim).map_err(|error| FacadeError::Id(error.to_string()))?,
        community_snapshot_version: CommunitySnapshotVersion::new(
            settings.community_snapshot_version,
        ),
        settings: ControlSettings::new(entries)?,
        images: images
            .iter()
            .map(|image| ManifestImageInput {
                metadata: image.metadata.clone(),
                dr_priority: image.dr_priority,
                rerender_group: image.rerender_group,
                blob: image.blob.clone(),
                kind: BlobKind::Samples,
            })
            .collect(),
        nonce: Nonce::from_slice(&nonce)
            .ok_or_else(|| FacadeError::Input("nonce is not 32 bytes".to_owned()))?,
    };
    Ok(postcard::to_allocvec(&request).expect("manifest request is encodable"))
}

/// Builds the one manifest a send's passkey approval covers.
///
/// # Errors
/// Rejects a nonce that is not 32 bytes or a hash list the manifest cannot hold.
pub fn build_send_manifest_request(
    nonce: [u8; 32],
    manifest_hashes: Vec<ManifestHash>,
    attestation_hashes: Vec<looklab_upload::AttestationHash>,
) -> Result<Vec<u8>, FacadeError> {
    let request = BuildSendManifestRequest {
        nonce: Nonce::from_slice(&nonce)
            .ok_or_else(|| FacadeError::Input("nonce is not 32 bytes".to_owned()))?,
        manifest_hashes,
        attestation_hashes,
    };
    Ok(postcard::to_allocvec(&request).expect("send manifest request is encodable"))
}

pub fn encode_envelope_request(request: EncodeEnvelopeRequest) -> Vec<u8> {
    postcard::to_allocvec(&request).expect("envelope request is encodable")
}

pub fn solve_pow_request(
    challenge: [u8; 32],
    n_images: u32,
    params: PowParamsSpec,
    start: u64,
) -> Result<Vec<u8>, FacadeError> {
    let request = SolvePowRequest {
        challenge: Challenge::from_slice(&challenge)
            .ok_or_else(|| FacadeError::Input("challenge is not 32 bytes".to_owned()))?,
        n_images,
        params,
        start,
    };
    Ok(postcard::to_allocvec(&request).expect("pow request is encodable"))
}

pub fn parse_envelope_request(bytes: Vec<u8>, limits: Limits) -> Vec<u8> {
    let request = ParseEnvelopeRequest { bytes, limits };
    postcard::to_allocvec(&request).expect("parse request is encodable")
}

pub fn decode_reply(bytes: &[u8]) -> Result<Response, FacadeError> {
    let (reply, rest) = postcard::take_from_bytes::<Result<Response, ModuleError>>(bytes)
        .map_err(|error| FacadeError::Reply(error.to_string()))?;
    if !rest.is_empty() {
        return Err(FacadeError::Reply(format!(
            "{} trailing bytes after the module reply",
            rest.len()
        )));
    }
    reply.map_err(FacadeError::Module)
}

pub fn decode_prepare_reply(bytes: &[u8]) -> Result<PrepareResponse, FacadeError> {
    match decode_reply(bytes)? {
        Response::Prepare(response) => Ok(response),
        other => Err(FacadeError::Reply(format!(
            "prepare reply came back as {}",
            response_name(&other)
        ))),
    }
}

pub fn decode_prepare_stage_reply(bytes: &[u8]) -> Result<Option<String>, FacadeError> {
    match decode_reply(bytes)? {
        Response::PrepareStage => Ok(None),
        Response::AlignmentRejected { message } => Ok(Some(message)),
        other => Err(FacadeError::Reply(format!(
            "prepare stage reply came back as {}",
            response_name(&other)
        ))),
    }
}

pub fn decode_sample_jpeg_reply(bytes: &[u8]) -> Result<PreparedImageView, FacadeError> {
    match decode_reply(bytes)? {
        Response::SampleJpeg(image) => Ok(image),
        other => Err(FacadeError::Reply(format!(
            "sample JPEG reply came back as {}",
            response_name(&other)
        ))),
    }
}

pub fn decode_build_manifest_reply(bytes: &[u8]) -> Result<BuildManifestResponse, FacadeError> {
    match decode_reply(bytes)? {
        Response::BuildManifest(response) => Ok(response),
        other => Err(FacadeError::Reply(format!(
            "manifest reply came back as {}",
            response_name(&other)
        ))),
    }
}

pub fn decode_build_send_manifest_reply(
    bytes: &[u8],
) -> Result<BuildSendManifestResponse, FacadeError> {
    match decode_reply(bytes)? {
        Response::BuildSendManifest(response) => Ok(response),
        other => Err(FacadeError::Reply(format!(
            "send manifest reply came back as {}",
            response_name(&other)
        ))),
    }
}

pub fn decode_encode_reply(bytes: &[u8]) -> Result<EncodeEnvelopeResponse, FacadeError> {
    match decode_reply(bytes)? {
        Response::EncodeEnvelope(response) => Ok(response),
        other => Err(FacadeError::Reply(format!(
            "envelope reply came back as {}",
            response_name(&other)
        ))),
    }
}

pub fn decode_pow_reply(bytes: &[u8]) -> Result<SolvePowResponse, FacadeError> {
    match decode_reply(bytes)? {
        Response::SolvePow(response) => Ok(response),
        other => Err(FacadeError::Reply(format!(
            "pow reply came back as {}",
            response_name(&other)
        ))),
    }
}

pub fn decode_parse_reply(bytes: &[u8]) -> Result<ParseEnvelopeResponse, FacadeError> {
    match decode_reply(bytes)? {
        Response::ParseEnvelope(response) => Ok(*response),
        other => Err(FacadeError::Reply(format!(
            "parse reply came back as {}",
            response_name(&other)
        ))),
    }
}

fn response_name(response: &Response) -> &'static str {
    match response {
        Response::Version(_) => "version",
        Response::Prepare(_) => "prepare",
        Response::BuildManifest(_) => "manifest",
        Response::BuildSendManifest(_) => "send manifest",
        Response::EncodeEnvelope(_) => "envelope",
        Response::SolvePow(_) => "pow",
        Response::ParseEnvelope(_) => "parse",
        Response::PrepareStage => "prepare stage",
        Response::SampleJpeg(_) => "sample JPEG",
        Response::AlignmentRejected { .. } => "alignment rejected",
    }
}

/// The serial bytes the module's encode request carries.
pub fn serial_ascii(serial: &RawSerial) -> Vec<u8> {
    let mut field = Vec::new();
    serial.write_envelope_field(&mut field);
    field.get(2..).map(<[u8]>::to_vec).unwrap_or_default()
}

pub fn manifest_hash(bytes: &[u8]) -> Option<ManifestHash> {
    ManifestHash::from_slice(bytes)
}

/// The EXIF serial of `bytes`, for the envelope only.
pub fn serial_ascii_for_file(bytes: &[u8]) -> Option<Vec<u8>> {
    let metadata = looklab_meta::parse(bytes).ok()?;
    serial_ascii_from_metadata(&metadata)
}

/// For the envelope only.
pub fn serial_ascii_from_metadata(metadata: &looklab_meta::ParsedMetadata) -> Option<Vec<u8>> {
    metadata.body_serial().map(serial_ascii)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_stage_distinguishes_alignment_rejection_from_protocol_failure() {
        let encode =
            |response| postcard::to_allocvec(&Ok::<Response, ModuleError>(response)).unwrap();
        assert_eq!(
            decode_prepare_stage_reply(&encode(Response::PrepareStage)).unwrap(),
            None
        );
        let message = "JPEG does not overlap RAW".to_owned();
        assert_eq!(
            decode_prepare_stage_reply(&encode(Response::AlignmentRejected {
                message: message.clone(),
            }))
            .unwrap(),
            Some(message)
        );
        let fatal = postcard::to_allocvec(&Err::<Response, ModuleError>(ModuleError::Prep {
            message: "decoder error".to_owned(),
        }))
        .unwrap();
        assert!(matches!(
            decode_prepare_stage_reply(&fatal),
            Err(FacadeError::Module(ModuleError::Prep { .. }))
        ));
        assert!(decode_prepare_stage_reply(&[255]).is_err());
    }

    fn version_reply(version: looklab_prep_module::VersionResponse) -> Vec<u8> {
        postcard::to_allocvec(&Ok::<Response, ModuleError>(Response::Version(version)))
            .expect("version reply encodes")
    }

    #[test]
    fn accepts_the_module_this_build_encodes() {
        assert!(check_module_version(&version_reply(looklab_prep_module::version())).is_ok());
    }

    #[test]
    fn rejects_a_different_module_abi() {
        let mut version = looklab_prep_module::version();
        version.module_abi_version += 1;
        assert!(matches!(
            check_module_version(&version_reply(version)),
            Err(FacadeError::ModuleVersion { .. })
        ));
    }

    #[test]
    fn rejects_a_different_prep_version() {
        let mut version = looklab_prep_module::version();
        version.prep_version += 1;
        assert!(matches!(
            check_module_version(&version_reply(version)),
            Err(FacadeError::ModuleVersion { .. })
        ));
    }

    #[test]
    fn rejects_a_different_build_id() {
        let mut version = looklab_prep_module::version();
        version.build_id[0] ^= 1;
        assert!(matches!(
            check_module_version(&version_reply(version)),
            Err(FacadeError::ModuleVersion { .. })
        ));
    }
}
