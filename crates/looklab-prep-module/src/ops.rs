// SPDX-License-Identifier: AGPL-3.0-or-later

use looklab_meta::RawSerial;
use looklab_prep::{
    PrepParams, PreparedImage, PriorTransform, SamplingSeed, SeedFile, StreamingGroup,
    prepare_group_with_decoded_raw,
};
use looklab_raw::{DecodedRaw, RawDecoder, RawlerDecoder};
use looklab_samples::{PriorTransformVersion, encode};
use looklab_upload::{
    Challenge, DEFAULT_MAX_BATCHES, Envelope, EnvelopeParts, Limits, ManifestImage, PendingMode,
    PowParams, PowSolutions, RerenderGroupId, SendManifest, VERSION, VERSION_V6,
    canonical_manifest_bytes_for, canonical_send_manifest_bytes, encode_envelope_versioned,
    manifest_hash_bytes, parse_envelope_strict, parse_manifest_versioned, send_manifest_hash,
    solve,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::error::ModuleError;
use crate::types::{
    AlignmentSummary, BlobSummary, BuildManifestRequest, BuildManifestResponse,
    BuildSendManifestRequest, BuildSendManifestResponse, EncodeEnvelopeRequest,
    EncodeEnvelopeResponse, ParseEnvelopeRequest, ParseEnvelopeResponse, PrepareResponse,
    PreparedImageView, PriorTransformSpec, SolvePowRequest, SolvePowResponse,
};

const SEED_KEY: &str = "module-input";

#[derive(Deserialize)]
pub(crate) struct PrepareInput<'a> {
    #[serde(borrow)]
    raw: &'a [u8],
    #[serde(borrow)]
    jpegs: Vec<&'a [u8]>,
    prior: PriorTransformSpec,
    seed: [u8; 32],
    params: PrepParams,
}

pub(crate) fn prepare(request: PrepareInput<'_>) -> Result<PrepareResponse, ModuleError> {
    if request.jpegs.is_empty() {
        return Err(ModuleError::prep("a group needs at least one JPEG"));
    }
    let decoded = RawlerDecoder
        .decode(request.raw)
        .map_err(ModuleError::prep)?;
    let prior = prior_transform(&request.prior, &decoded)?;
    let seed = sampling_seed(request.seed, prior.version())?;
    let prepared = prepare_group_with_decoded_raw(
        request.raw,
        decoded,
        &request.jpegs,
        &prior,
        seed,
        &request.params,
    )
    .map_err(ModuleError::prep)?;

    let mut images = Vec::with_capacity(prepared.len());
    for image in prepared {
        images.push(prepared_view(image)?);
    }
    Ok(PrepareResponse { images })
}

pub(crate) fn prepared_view(image: PreparedImage) -> Result<PreparedImageView, ModuleError> {
    let alignment = AlignmentSummary {
        correlation: image.alignment.correlation,
        residual_px: image.alignment.residual_px,
    };
    Ok(PreparedImageView {
        blob: encode(&image.samples).map_err(ModuleError::prep)?,
        metadata: (&image.sanitized).into(),
        dr_priority: image
            .sanitized
            .look
            .as_ref()
            .and_then(|look| look.dr_priority),
        removed: image
            .removed
            .iter()
            .map(|field| field.label().to_owned())
            .collect(),
        rerender_group: image
            .samples
            .header()
            .rerender_group
            .map(|group| *group.as_bytes()),
        alignment,
    })
}

#[derive(Deserialize)]
pub(crate) struct BeginPrepareInput<'a> {
    raw: &'a [u8],
    first_jpeg: &'a [u8],
    prior: PriorTransformSpec,
    seed: [u8; 32],
    params: PrepParams,
    pub(crate) members: u32,
}

pub(crate) fn begin_prepare(
    request: BeginPrepareInput<'_>,
) -> Result<Result<StreamingGroup, String>, ModuleError> {
    if request.members == 0 {
        return Err(ModuleError::prep("a group needs at least one JPEG"));
    }
    let decoded = RawlerDecoder
        .decode(request.raw)
        .map_err(ModuleError::prep)?;
    let prior = prior_transform(&request.prior, &decoded)?;
    let seed = sampling_seed(request.seed, prior.version())?;
    match StreamingGroup::begin(
        request.raw,
        decoded,
        request.first_jpeg,
        &prior,
        seed,
        &request.params,
        request.members as usize,
    ) {
        Ok(group) => Ok(Ok(group)),
        Err(
            error @ (looklab_prep::PrepError::AlignNoOverlap
            | looklab_prep::PrepError::AlignLowCorrelation { .. }),
        ) => Ok(Err(error.to_string())),
        Err(error) => Err(ModuleError::prep(error)),
    }
}

#[derive(Deserialize)]
pub(crate) struct ObserveJpegInput<'a> {
    pub(crate) jpeg: &'a [u8],
}

#[derive(Deserialize)]
pub(crate) struct SampleJpegInput<'a> {
    pub(crate) index: u32,
    pub(crate) jpeg: &'a [u8],
}

fn prior_transform(
    spec: &PriorTransformSpec,
    decoded: &DecodedRaw,
) -> Result<PriorTransform, ModuleError> {
    match *spec {
        PriorTransformSpec::Matrix {
            xyz_from_camera,
            cct_k,
            version,
        } => Ok(PriorTransform::new(
            xyz_from_camera,
            cct_k,
            PriorTransformVersion::new(version),
        )),
        PriorTransformSpec::CameraMatrices { version } => {
            let matrices = decoded
                .color_matrices
                .as_ref()
                .ok_or(ModuleError::NoColorMatrices)?;
            PriorTransform::from_camera_matrices(
                matrices,
                decoded.as_shot_wb,
                PriorTransformVersion::new(version),
            )
            .map_err(ModuleError::prep)
        }
    }
}

/// Prep exports seeds only through the local seed-file channel.
fn sampling_seed(
    bytes: [u8; 32],
    version: PriorTransformVersion,
) -> Result<SamplingSeed, ModuleError> {
    let key = looklab_prep::LocalImageKey::new(SEED_KEY)
        .ok_or_else(|| ModuleError::prep("seed key is invalid"))?;
    let json = format!(
        "{{\"format\":\"looklab-seeds/1\",\"prior_transform_version\":{},\"entries\":[{{\"key\":\"{SEED_KEY}\",\"seed\":\"{}\"}}]}}",
        version.get(),
        to_hex(&bytes)
    );
    let file = SeedFile::from_json(&json).map_err(ModuleError::prep)?;
    file.seed_for(&key)
        .ok_or_else(|| ModuleError::prep("seed file has no entry"))
}

fn to_hex(bytes: &[u8; 32]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn build_manifest(
    request: BuildManifestRequest,
) -> Result<BuildManifestResponse, ModuleError> {
    let mut images = Vec::with_capacity(request.images.len());
    let mut evidence = Vec::new();
    for (index, image) in request.images.into_iter().enumerate() {
        if let Some(priority) = image.dr_priority {
            evidence.push(priority);
        }
        image
            .metadata
            .validate()
            .map_err(|error| ModuleError::Metadata {
                index,
                message: error.to_string(),
            })?;
        images.push(ManifestImage {
            meta: image.metadata,
            rerender_group: image.rerender_group.map(RerenderGroupId::new),
            blob_sha256: sha256(&image.blob),
            blob_kind: image.kind,
        });
    }
    let manifest = looklab_upload::BatchManifest {
        kind: request.kind,
        intent: request.intent,
        render_class: request.render_class,
        monochrome_authorization: request.monochrome_authorization,
        body: request.body,
        firmware_version: request.firmware,
        sim_key: request.sim,
        community_snapshot_version: request.community_snapshot_version,
        settings: request.settings,
        images,
    };
    manifest
        .validate_render_class()
        .map_err(|error| ModuleError::Manifest {
            message: error.to_string(),
        })?;
    let pending_mode = if evidence.is_empty() {
        None
    } else {
        Some(PendingMode::DynamicRangePriority(evidence))
    };
    let version = if pending_mode.is_some() {
        VERSION_V6
    } else {
        VERSION
    };
    let manifest_bytes = canonical_manifest_bytes_for(&manifest, pending_mode.as_ref());
    parse_manifest_versioned(version, &manifest_bytes, &Limits::default()).map_err(|error| {
        ModuleError::Manifest {
            message: error.to_string(),
        }
    })?;
    let hash = manifest_hash_bytes(&manifest_bytes);
    Ok(BuildManifestResponse {
        version,
        manifest_bytes,
        manifest_hash: hash,
        challenge: Challenge::new(&request.nonce, &hash),
    })
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

pub(crate) fn build_send_manifest(
    request: BuildSendManifestRequest,
) -> Result<BuildSendManifestResponse, ModuleError> {
    let send_manifest = SendManifest::canonical_with_attestations(
        request.manifest_hashes,
        request.attestation_hashes,
    )
    .map_err(|error| ModuleError::SendManifest {
        message: error.to_string(),
    })?;
    let hash = send_manifest_hash(&send_manifest);
    Ok(BuildSendManifestResponse {
        send_manifest_bytes: canonical_send_manifest_bytes(&send_manifest),
        send_manifest_hash: hash,
        challenge: Challenge::for_send(&request.nonce, &hash),
    })
}

pub(crate) fn encode_envelope(
    request: EncodeEnvelopeRequest,
) -> Result<EncodeEnvelopeResponse, ModuleError> {
    if !matches!(request.version, VERSION | VERSION_V6) {
        return Err(ModuleError::Manifest {
            message: format!("unsupported envelope version {}", request.version),
        });
    }
    let send_manifest: SendManifest =
        postcard::from_bytes(&request.send_manifest_bytes).map_err(|error| {
            ModuleError::SendManifest {
                message: error.to_string(),
            }
        })?;
    if canonical_send_manifest_bytes(&send_manifest) != request.send_manifest_bytes {
        return Err(ModuleError::SendManifest {
            message: "bytes are not the canonical encoding of the send manifest".to_owned(),
        });
    }
    send_manifest
        .validate(
            DEFAULT_MAX_BATCHES,
            looklab_upload::DEFAULT_MAX_ATTESTATIONS,
        )
        .map_err(|error| ModuleError::SendManifest {
            message: error.to_string(),
        })?;
    let limits = Limits::default();
    let (manifest, pending_mode) =
        parse_manifest_versioned(request.version, &request.manifest_bytes, &limits).map_err(
            |error| ModuleError::Manifest {
                message: error.to_string(),
            },
        )?;
    let hash = manifest_hash_bytes(&request.manifest_bytes);
    if !send_manifest.contains(&hash) {
        return Err(ModuleError::SendManifest {
            message: "the batch manifest is not listed in the send manifest".to_owned(),
        });
    }
    manifest
        .validate_render_class()
        .map_err(|error| ModuleError::Manifest {
            message: error.to_string(),
        })?;
    let images = manifest.images.len();
    if request.blobs.len() != images {
        return Err(ModuleError::BlobCount {
            count: request.blobs.len(),
            images,
        });
    }
    if images == 0 {
        return Err(ModuleError::Manifest {
            message: "a batch needs at least one image".to_owned(),
        });
    }
    for (index, (image, blob)) in manifest.images.iter().zip(&request.blobs).enumerate() {
        image
            .meta
            .validate()
            .map_err(|error| ModuleError::Metadata {
                index,
                message: error.to_string(),
            })?;
        if blob.len() > limits.max_blob_bytes || sha256(blob) != image.blob_sha256 {
            return Err(ModuleError::EncodeEnvelope {
                message: format!("prepared blob {index} does not match the approved manifest"),
            });
        }
    }
    let serial = request
        .serial
        .as_deref()
        .map(RawSerial::from_envelope_ascii)
        .transpose()
        .map_err(ModuleError::encode_envelope)?;
    let pow = PowSolutions::new(request.pow);
    let parts = EnvelopeParts {
        nonce: request.nonce,
        send_manifest: &send_manifest,
        manifest: &manifest,
        session_signature: &request.session_signature,
        pow: &pow,
        serial: serial.as_ref(),
        blobs: &request.blobs,
    };
    let send_hash = send_manifest_hash(&send_manifest);
    Ok(EncodeEnvelopeResponse {
        envelope: encode_envelope_versioned(&parts, pending_mode.as_ref()),
        manifest_hash: hash,
        send_manifest_hash: send_hash,
        challenge: Challenge::for_send(&request.nonce, &send_hash),
    })
}

pub(crate) fn solve_pow(request: SolvePowRequest) -> Result<SolvePowResponse, ModuleError> {
    let params = PowParams {
        memory_kib: request.params.memory_kib,
        iterations: request.params.iterations,
        difficulty_bits_per_image: request.params.difficulty_bits_per_image,
    };
    let solutions = solve(&request.challenge, request.n_images, &params, request.start)
        .map_err(ModuleError::pow)?;
    Ok(SolvePowResponse {
        solutions: *solutions.as_array(),
    })
}

pub(crate) fn parse_envelope(
    request: ParseEnvelopeRequest,
) -> Result<ParseEnvelopeResponse, ModuleError> {
    let envelope = parse_envelope_strict(&request.bytes, &request.limits)
        .map_err(ModuleError::parse_envelope)?;
    let Envelope {
        version,
        pending_mode,
        nonce,
        send_manifest,
        send_manifest_bytes,
        send_manifest_hash,
        manifest,
        manifest_bytes,
        session_signature,
        pow,
        serial,
        blobs,
    } = envelope;
    let hash = manifest_hash_bytes(&manifest_bytes);
    let mut summaries = Vec::with_capacity(blobs.len());
    for (index, blob) in blobs.iter().enumerate() {
        summaries.push(BlobSummary {
            index: u32::try_from(index)
                .map_err(|_| ModuleError::parse_envelope("blob index does not fit u32"))?,
            len: u32::try_from(blob.len())
                .map_err(|_| ModuleError::parse_envelope("blob length does not fit u32"))?,
            sha256: sha256(blob),
            kind: manifest.images[index].blob_kind,
        });
    }
    Ok(ParseEnvelopeResponse {
        version,
        pending_mode,
        body_bytes: request.bytes.len() as u64,
        nonce,
        send_manifest,
        send_manifest_bytes,
        send_manifest_hash,
        manifest,
        manifest_bytes,
        manifest_hash: hash,
        challenge: Challenge::new(&nonce, &hash),
        session_signature,
        pow: *pow.as_array(),
        serial_present: serial.is_some(),
        blobs: summaries,
    })
}
