// SPDX-License-Identifier: AGPL-3.0-or-later
//! Canonical upload envelope ([docs/03 §2.3](../../../docs/03-data-model.md)).
//!
//! Encoding is total for values that satisfy the field limits; decoding rejects
//! every deviation from the layout with its own error variant.

use looklab_meta::{
    MAX_FIRMWARE_ID_LEN, MAX_FIRMWARE_VERSION_LEN, MAX_LOOK_SLUG_LEN, MAX_LOOK_VERSION_LEN,
    RawSerial,
};
use sha2::{Digest, Sha256};

use crate::ids::{MAX_BODY_ID_LEN, MAX_FIRMWARE_LEN, MAX_SLUG_LEN};
use crate::manifest::{
    BatchManifest, BlobKind, IntentError, PendingMode, RenderClassError,
    canonical_manifest_bytes_for, manifest_hash, manifest_hash_bytes,
};
use crate::metadata::MetadataError;
use crate::nonce::{Challenge, ManifestHash, Nonce, SendManifestHash};
use crate::pow::{POW_K, PowSolutions};
use crate::request::{SESSION_SIGNATURE_LEN, SessionSignature};
use crate::send::{
    DEFAULT_MAX_ATTESTATIONS, DEFAULT_MAX_BATCHES, SendManifest, SendManifestError,
    canonical_send_manifest_bytes, send_manifest_hash,
};
use crate::webauthn::{
    MAX_AUTHENTICATOR_DATA, MAX_CLIENT_DATA_JSON, MAX_SIGNATURE, WebAuthnAssertion,
};

pub const MAGIC: [u8; 6] = *b"LLUPLD";
pub const VERSION: u16 = 5;
pub const VERSION_V6: u16 = 6;

/// The envelope version that carried one passkey assertion per send.
pub const VERSION_V4: u16 = 4;

const NONCE_OFFSET: usize = MAGIC.len() + 2;

pub const DEFAULT_MAX_BODY_BYTES: usize = 256 * 1024 * 1024;
pub const DEFAULT_MAX_MANIFEST_BYTES: usize = 1024 * 1024;
pub const DEFAULT_MAX_IMAGES: usize = 100;
pub const DEFAULT_MAX_BLOB_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Limits {
    pub max_body_bytes: usize,
    pub max_manifest_bytes: usize,
    pub max_images: usize,
    pub max_blob_bytes: usize,
    pub max_batches: usize,
    #[serde(default = "default_max_attestations")]
    pub max_attestations: usize,
}

fn default_max_attestations() -> usize {
    crate::send::DEFAULT_MAX_ATTESTATIONS
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            max_manifest_bytes: DEFAULT_MAX_MANIFEST_BYTES,
            max_images: DEFAULT_MAX_IMAGES,
            max_blob_bytes: DEFAULT_MAX_BLOB_BYTES,
            max_batches: DEFAULT_MAX_BATCHES,
            max_attestations: DEFAULT_MAX_ATTESTATIONS,
        }
    }
}

#[derive(Clone, Copy)]
pub struct EnvelopeParts<'a> {
    pub nonce: Nonce,
    pub send_manifest: &'a SendManifest,
    pub manifest: &'a BatchManifest,
    pub session_signature: &'a SessionSignature,
    pub pow: &'a PowSolutions,
    pub serial: Option<&'a RawSerial>,
    pub blobs: &'a [Vec<u8>],
}

pub struct Envelope {
    pub version: u16,
    pub pending_mode: Option<PendingMode>,
    pub nonce: Nonce,
    pub send_manifest: SendManifest,
    pub send_manifest_bytes: Vec<u8>,
    pub send_manifest_hash: SendManifestHash,
    pub manifest: BatchManifest,
    pub manifest_bytes: Vec<u8>,
    pub session_signature: SessionSignature,
    pub pow: PowSolutions,
    pub serial: Option<RawSerial>,
    pub blobs: Vec<Vec<u8>>,
}

/// An envelope recorded under the superseded passkey-per-send protocol.
///
/// Only `verify-payload` reads it, for HARs recorded before version 5.
pub struct EnvelopeV4 {
    pub nonce: Nonce,
    pub send_manifest: SendManifest,
    pub send_manifest_bytes: Vec<u8>,
    pub send_manifest_hash: SendManifestHash,
    pub manifest: BatchManifest,
    pub manifest_bytes: Vec<u8>,
    pub assertion: WebAuthnAssertion,
    pub pow: PowSolutions,
    pub serial: Option<RawSerial>,
    pub blobs: Vec<Vec<u8>>,
}

impl EnvelopeV4 {
    pub fn challenge(&self) -> Challenge {
        Challenge::for_send(&self.nonce, &self.send_manifest_hash)
    }

    pub fn pow_challenge(&self) -> Challenge {
        Challenge::new(&self.nonce, &self.manifest_hash())
    }

    pub fn manifest_hash(&self) -> ManifestHash {
        manifest_hash(&self.manifest)
    }
}

struct Parsed {
    version: u16,
    pending_mode: Option<PendingMode>,
    nonce: Nonce,
    send_manifest: SendManifest,
    send_manifest_bytes: Vec<u8>,
    send_manifest_hash: SendManifestHash,
    manifest: BatchManifest,
    manifest_bytes: Vec<u8>,
    signature: ParsedSignature,
    pow: PowSolutions,
    serial: Option<RawSerial>,
    blobs: Vec<Vec<u8>>,
}

enum ParsedSignature {
    Session(SessionSignature),
    Assertion(WebAuthnAssertion),
}

impl Envelope {
    pub fn manifest_hash(&self) -> ManifestHash {
        manifest_hash_bytes(&self.manifest_bytes)
    }

    pub fn challenge(&self) -> Challenge {
        Challenge::for_send(&self.nonce, &self.send_manifest_hash)
    }

    pub fn pow_challenge(&self) -> Challenge {
        Challenge::new(&self.nonce, &self.manifest_hash())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestField {
    LookSlug,
    Body,
    FirmwareVersion,
    SimKey,
    ControlKey,
    CardIdentifier,
}

impl core::fmt::Display for ManifestField {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::LookSlug => "look slug",
            Self::Body => "body id",
            Self::FirmwareVersion => "firmware version",
            Self::SimKey => "sim key",
            Self::ControlKey => "control key",
            Self::CardIdentifier => "card identifier",
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EnvelopeError {
    #[error("envelope of {len} bytes exceeds the {max}-byte limit")]
    BodyTooLarge { len: usize, max: usize },
    #[error("envelope ends before byte {needed} (length {len})")]
    Truncated { needed: usize, len: usize },
    #[error("bad magic {found:02x?}, expected {expected:02x?}")]
    BadMagic { found: [u8; 6], expected: [u8; 6] },
    #[error("unsupported envelope version {0}")]
    UnsupportedVersion(u16),
    #[error("manifest of {len} bytes exceeds the {max}-byte limit")]
    ManifestTooLong { len: usize, max: usize },
    #[error("manifest is not a valid postcard BatchManifest")]
    ManifestCodec(#[source] postcard::Error),
    #[error("manifest has {len} unexpected trailing bytes")]
    ManifestTrailingBytes { len: usize },
    #[error("manifest is not in canonical encoding")]
    ManifestNotCanonical,
    #[error("invalid version-6 pending mode extension")]
    PendingModeInvalid,
    #[error("send manifest of {len} bytes exceeds the {max}-byte limit")]
    SendManifestTooLong { len: usize, max: usize },
    #[error("send manifest is not a valid postcard SendManifest")]
    SendManifestCodec(#[source] postcard::Error),
    #[error("send manifest has {len} unexpected trailing bytes")]
    SendManifestTrailingBytes { len: usize },
    #[error("send manifest is not in canonical encoding")]
    SendManifestNotCanonical,
    #[error("send manifest has {count} batches, outside 1..={max}")]
    SendManifestCountOutOfRange { count: usize, max: usize },
    #[error("send manifest entry {index} repeats an earlier batch hash")]
    SendManifestDuplicate { index: usize },
    #[error("send manifest entry {index} is not in canonical order")]
    SendManifestOrder { index: usize },
    #[error("send manifest has {count} attestations, outside 0..={max}")]
    SendManifestAttestationCountOutOfRange { count: usize, max: usize },
    #[error("send manifest attestation {index} repeats an earlier hash")]
    SendManifestAttestationDuplicate { index: usize },
    #[error("send manifest attestation {index} is not in canonical order")]
    SendManifestAttestationOrder { index: usize },
    #[error("send manifest attestation {index} is also a batch hash")]
    SendManifestAttestationIsBatch { index: usize },
    #[error("send manifest version {0} is not supported")]
    SendManifestVersion(u8),
    #[error("the batch manifest hash is not listed in the send manifest")]
    BatchNotInSendManifest,
    #[error("batch has {count} images, outside 1..={max}")]
    ImageCountOutOfRange { count: usize, max: usize },
    #[error("{field} of {len} bytes exceeds the {max}-byte limit")]
    ManifestStringTooLong {
        field: ManifestField,
        len: usize,
        max: usize,
    },
    #[error("image {index} metadata is invalid: {source}")]
    MetadataInvalid {
        index: usize,
        #[source]
        source: MetadataError,
    },
    #[error("batch intent does not match its images: {source}")]
    IntentInvalid {
        #[source]
        source: IntentError,
    },
    #[error("batch render classification is invalid: {source}")]
    RenderClassInvalid {
        #[source]
        source: RenderClassError,
    },
    #[error("credential id is empty")]
    CredentialIdEmpty,
    #[error("authenticator data of {len} bytes exceeds the {max}-byte limit")]
    AuthenticatorDataTooLong { len: usize, max: usize },
    #[error("client_data_json of {len} bytes exceeds the {max}-byte limit")]
    ClientDataJsonTooLong { len: usize, max: usize },
    #[error("signature of {len} bytes exceeds the {max}-byte limit")]
    SignatureTooLong { len: usize, max: usize },
    #[error("proof-of-work has {found} sub-puzzles, expected {expected}")]
    WrongPowCount { found: u8, expected: u8 },
    #[error("serial tag {0} is neither 0 (absent) nor 1 (present)")]
    BadSerialTag(u8),
    #[error("serial is not valid ASCII")]
    InvalidSerial(#[source] looklab_meta::MetaError),
    #[error("blob count {count} does not match the manifest's {images} images")]
    BlobCountMismatch { count: usize, images: usize },
    #[error("blob {index} of {len} bytes exceeds the {max}-byte limit")]
    BlobTooLong {
        index: usize,
        len: usize,
        max: usize,
    },
    #[error("blob {index} does not hash to the manifest's sha256")]
    BlobHashMismatch { index: usize },
    #[error("blob {index} is not a valid {kind:?} blob")]
    BlobInvalid {
        index: usize,
        kind: BlobKind,
        #[source]
        source: looklab_samples::Error,
    },
    #[error("{count} unexpected bytes after the last blob")]
    TrailingBytes { count: usize },
}

/// Encodes the canonical layout.
///
/// # Panics
///
/// If a field length exceeds its envelope limit; [`parse_envelope_strict`]
/// enforces the same limits on the wire.
pub fn encode_envelope(parts: &EnvelopeParts<'_>) -> Vec<u8> {
    encode_envelope_versioned(parts, None)
}

pub fn encode_envelope_versioned(
    parts: &EnvelopeParts<'_>,
    pending_mode: Option<&PendingMode>,
) -> Vec<u8> {
    assert!(
        pending_mode.is_none_or(|mode| mode.valid_for(parts.manifest)),
        "invalid pending mode"
    );
    let version = if pending_mode.is_some() {
        VERSION_V6
    } else {
        VERSION
    };
    let send_manifest_bytes = canonical_send_manifest_bytes(parts.send_manifest);
    let manifest_bytes = canonical_manifest_bytes_for(parts.manifest, pending_mode);
    assert!(
        parts
            .send_manifest
            .validate(DEFAULT_MAX_BATCHES, crate::send::DEFAULT_MAX_ATTESTATIONS)
            .is_ok(),
        "send manifest is not canonical"
    );
    assert!(
        parts
            .send_manifest
            .contains(&manifest_hash_bytes(&manifest_bytes)),
        "the batch manifest is not listed in the send manifest"
    );
    assert!(
        parts.blobs.len() == parts.manifest.images.len(),
        "blob count must match the manifest image count"
    );
    assert!(
        parts.manifest.validate_render_class().is_ok(),
        "batch render classification is invalid"
    );

    let mut out = Vec::with_capacity(
        NONCE_OFFSET
            + 32
            + 4
            + send_manifest_bytes.len()
            + 4
            + manifest_bytes.len()
            + 1024
            + parts.blobs.len() * 1024,
    );
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&version.to_le_bytes());
    out.extend_from_slice(parts.nonce.as_bytes());
    out.extend_from_slice(&(send_manifest_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&send_manifest_bytes);
    out.extend_from_slice(&(manifest_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&manifest_bytes);

    out.extend_from_slice(parts.session_signature.as_bytes());

    out.push(POW_K as u8);
    for solution in parts.pow.iter() {
        out.extend_from_slice(&solution.to_le_bytes());
    }

    match parts.serial {
        Some(serial) => serial.write_envelope_field(&mut out),
        None => out.push(0),
    }

    assert!(
        parts.blobs.len() <= u16::MAX as usize,
        "blob count over the envelope limit"
    );
    out.extend_from_slice(&(parts.blobs.len() as u16).to_le_bytes());
    for blob in parts.blobs {
        out.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        out.extend_from_slice(blob);
    }
    out
}

/// Reads the nonce at its fixed offset.
pub fn peek_nonce(bytes: &[u8]) -> Result<Nonce, EnvelopeError> {
    let needed = NONCE_OFFSET + 32;
    if bytes.len() < needed {
        return Err(EnvelopeError::Truncated {
            needed,
            len: bytes.len(),
        });
    }
    Nonce::from_slice(&bytes[NONCE_OFFSET..needed]).ok_or(EnvelopeError::Truncated {
        needed,
        len: bytes.len(),
    })
}

/// Parses a current session-signed version-5 or version-6 envelope.
pub fn parse_envelope_strict(bytes: &[u8], limits: &Limits) -> Result<Envelope, EnvelopeError> {
    let parsed = parse_envelope(bytes, limits, None)?;
    let ParsedSignature::Session(session_signature) = parsed.signature else {
        return Err(EnvelopeError::UnsupportedVersion(VERSION_V4));
    };
    Ok(Envelope {
        version: parsed.version,
        pending_mode: parsed.pending_mode,
        nonce: parsed.nonce,
        send_manifest: parsed.send_manifest,
        send_manifest_bytes: parsed.send_manifest_bytes,
        send_manifest_hash: parsed.send_manifest_hash,
        manifest: parsed.manifest,
        manifest_bytes: parsed.manifest_bytes,
        session_signature,
        pow: parsed.pow,
        serial: parsed.serial,
        blobs: parsed.blobs,
    })
}

/// Parses a version-4 envelope, which `verify-payload` still reads for historical HARs.
pub fn parse_envelope_v4(bytes: &[u8], limits: &Limits) -> Result<EnvelopeV4, EnvelopeError> {
    let parsed = parse_envelope(bytes, limits, Some(VERSION_V4))?;
    let ParsedSignature::Assertion(assertion) = parsed.signature else {
        return Err(EnvelopeError::UnsupportedVersion(VERSION));
    };
    Ok(EnvelopeV4 {
        nonce: parsed.nonce,
        send_manifest: parsed.send_manifest,
        send_manifest_bytes: parsed.send_manifest_bytes,
        send_manifest_hash: parsed.send_manifest_hash,
        manifest: parsed.manifest,
        manifest_bytes: parsed.manifest_bytes,
        assertion,
        pow: parsed.pow,
        serial: parsed.serial,
        blobs: parsed.blobs,
    })
}

fn parse_envelope(
    bytes: &[u8],
    limits: &Limits,
    expected_version: Option<u16>,
) -> Result<Parsed, EnvelopeError> {
    if bytes.len() > limits.max_body_bytes {
        return Err(EnvelopeError::BodyTooLarge {
            len: bytes.len(),
            max: limits.max_body_bytes,
        });
    }
    let mut reader = Reader::new(bytes);

    let magic = reader.take(MAGIC.len())?;
    let magic: [u8; 6] = magic.try_into().expect("slice of the requested length");
    if magic != MAGIC {
        return Err(EnvelopeError::BadMagic {
            found: magic,
            expected: MAGIC,
        });
    }
    let version = reader.u16()?;
    if expected_version.map_or(!matches!(version, VERSION | VERSION_V6), |expected| {
        version != expected
    }) {
        return Err(EnvelopeError::UnsupportedVersion(version));
    }
    let nonce = Nonce::from_slice(reader.take(32)?).expect("slice of the requested length");

    let send_manifest_len = reader.u32()? as usize;
    if send_manifest_len > limits.max_manifest_bytes {
        return Err(EnvelopeError::SendManifestTooLong {
            len: send_manifest_len,
            max: limits.max_manifest_bytes,
        });
    }
    let send_manifest_bytes = reader.take(send_manifest_len)?;
    let (send_manifest, rest) = postcard::take_from_bytes::<SendManifest>(send_manifest_bytes)
        .map_err(EnvelopeError::SendManifestCodec)?;
    if !rest.is_empty() {
        return Err(EnvelopeError::SendManifestTrailingBytes { len: rest.len() });
    }
    if canonical_send_manifest_bytes(&send_manifest) != send_manifest_bytes {
        return Err(EnvelopeError::SendManifestNotCanonical);
    }
    send_manifest
        .validate(limits.max_batches, limits.max_attestations)
        .map_err(|error| match error {
            SendManifestError::UnsupportedVersion { found, .. } => {
                EnvelopeError::SendManifestVersion(found)
            }
            SendManifestError::Empty => EnvelopeError::SendManifestCountOutOfRange {
                count: 0,
                max: limits.max_batches,
            },
            SendManifestError::AttestationIsBatch { index } => {
                EnvelopeError::SendManifestAttestationIsBatch { index }
            }
            SendManifestError::TooMany { count, max } => {
                EnvelopeError::SendManifestCountOutOfRange { count, max }
            }
            SendManifestError::TooManyAttestations { count, max } => {
                EnvelopeError::SendManifestAttestationCountOutOfRange { count, max }
            }
            SendManifestError::Duplicate { index } => {
                EnvelopeError::SendManifestDuplicate { index }
            }
            SendManifestError::NotSorted { index } => EnvelopeError::SendManifestOrder { index },
            SendManifestError::DuplicateAttestation { index } => {
                EnvelopeError::SendManifestAttestationDuplicate { index }
            }
            SendManifestError::AttestationNotSorted { index } => {
                EnvelopeError::SendManifestAttestationOrder { index }
            }
        })?;

    let manifest_len = reader.u32()? as usize;
    if manifest_len > limits.max_manifest_bytes {
        return Err(EnvelopeError::ManifestTooLong {
            len: manifest_len,
            max: limits.max_manifest_bytes,
        });
    }
    let manifest_bytes = reader.take(manifest_len)?;
    let (manifest, pending_mode) = parse_manifest_versioned(version, manifest_bytes, limits)?;
    if !send_manifest.contains(&manifest_hash_bytes(manifest_bytes)) {
        return Err(EnvelopeError::BatchNotInSendManifest);
    }
    for (index, image) in manifest.images.iter().enumerate() {
        image
            .meta
            .validate()
            .map_err(|source| EnvelopeError::MetadataInvalid { index, source })?;
    }
    manifest
        .validate_intent()
        .map_err(|source| EnvelopeError::IntentInvalid { source })?;
    manifest
        .validate_render_class()
        .map_err(|source| EnvelopeError::RenderClassInvalid { source })?;

    let signature = match version {
        VERSION_V4 => {
            let credential_len = usize::from(reader.u8()?);
            if credential_len == 0 {
                return Err(EnvelopeError::CredentialIdEmpty);
            }
            let credential_id = reader.take(credential_len)?.to_vec();
            let authenticator_data = reader.u16_prefixed(MAX_AUTHENTICATOR_DATA, |len, max| {
                EnvelopeError::AuthenticatorDataTooLong { len, max }
            })?;
            let client_data_json = reader.u16_prefixed(MAX_CLIENT_DATA_JSON, |len, max| {
                EnvelopeError::ClientDataJsonTooLong { len, max }
            })?;
            let signature = reader.u16_prefixed(MAX_SIGNATURE, |len, max| {
                EnvelopeError::SignatureTooLong { len, max }
            })?;
            ParsedSignature::Assertion(WebAuthnAssertion {
                credential_id,
                authenticator_data,
                client_data_json,
                signature,
            })
        }
        _ => {
            let signature = reader.take(SESSION_SIGNATURE_LEN)?;
            ParsedSignature::Session(
                SessionSignature::from_slice(signature).expect("slice of the requested length"),
            )
        }
    };

    let k = reader.u8()?;
    if usize::from(k) != POW_K {
        return Err(EnvelopeError::WrongPowCount {
            found: k,
            expected: POW_K as u8,
        });
    }
    let mut solutions = [0u64; POW_K];
    for slot in &mut solutions {
        *slot = reader.u64()?;
    }
    let pow = PowSolutions::new(solutions);

    let serial = match reader.u8()? {
        0 => None,
        1 => {
            let len = usize::from(reader.u8()?);
            let ascii = reader.take(len)?;
            Some(RawSerial::from_envelope_ascii(ascii).map_err(EnvelopeError::InvalidSerial)?)
        }
        tag => return Err(EnvelopeError::BadSerialTag(tag)),
    };

    let blob_count = usize::from(reader.u16()?);
    if blob_count != manifest.images.len() {
        return Err(EnvelopeError::BlobCountMismatch {
            count: blob_count,
            images: manifest.images.len(),
        });
    }
    let mut blobs = Vec::with_capacity(blob_count);
    for (index, image) in manifest.images.iter().enumerate() {
        let len = reader.u32()? as usize;
        if len > limits.max_blob_bytes {
            return Err(EnvelopeError::BlobTooLong {
                index,
                len,
                max: limits.max_blob_bytes,
            });
        }
        let blob = reader.take(len)?;
        let digest = Sha256::digest(blob);
        if digest[..] != image.blob_sha256 {
            return Err(EnvelopeError::BlobHashMismatch { index });
        }
        match image.blob_kind {
            BlobKind::Samples => looklab_samples::decode(blob).map(|_| ()),
            BlobKind::PatchTable => looklab_samples::decode_patch_table(blob).map(|_| ()),
        }
        .map_err(|source| EnvelopeError::BlobInvalid {
            index,
            kind: image.blob_kind,
            source,
        })?;
        blobs.push(blob.to_vec());
    }
    if !reader.is_empty() {
        return Err(EnvelopeError::TrailingBytes {
            count: reader.remaining(),
        });
    }

    Ok(Parsed {
        version,
        pending_mode,
        nonce,
        send_manifest_hash: send_manifest_hash(&send_manifest),
        send_manifest_bytes: send_manifest_bytes.to_vec(),
        send_manifest,
        manifest,
        manifest_bytes: manifest_bytes.to_vec(),
        signature,
        pow,
        serial,
        blobs,
    })
}

/// Decode the manifest using the explicit envelope version, with the same
/// bounds and canonical encoding checks for both pre-parse and strict parse.
pub fn parse_manifest_versioned(
    version: u16,
    bytes: &[u8],
    limits: &Limits,
) -> Result<(BatchManifest, Option<PendingMode>), EnvelopeError> {
    if !matches!(version, VERSION_V4 | VERSION | VERSION_V6) {
        return Err(EnvelopeError::UnsupportedVersion(version));
    }
    if bytes.len() > limits.max_manifest_bytes {
        return Err(EnvelopeError::ManifestTooLong {
            len: bytes.len(),
            max: limits.max_manifest_bytes,
        });
    }
    if let Some(count) = scan_manifest_images(bytes)?
        && (count == 0 || count > limits.max_images)
    {
        return Err(EnvelopeError::ImageCountOutOfRange {
            count,
            max: limits.max_images,
        });
    }
    let (manifest, rest) =
        postcard::take_from_bytes::<BatchManifest>(bytes).map_err(EnvelopeError::ManifestCodec)?;
    let count = manifest.images.len();
    if count == 0 || count > limits.max_images {
        return Err(EnvelopeError::ImageCountOutOfRange {
            count,
            max: limits.max_images,
        });
    }
    let pending_mode = if version == VERSION_V6 {
        // Check the extension marker, typed variant and vector count before
        // decoding the vector, so its allocation is bounded by the base count.
        let (marker, after_marker) = postcard::take_from_bytes::<u16>(rest)
            .map_err(|_| EnvelopeError::PendingModeInvalid)?;
        let (variant, after_variant) = postcard::take_from_bytes::<u32>(after_marker)
            .map_err(|_| EnvelopeError::PendingModeInvalid)?;
        let (evidence_count, _) = postcard::take_from_bytes::<usize>(after_variant)
            .map_err(|_| EnvelopeError::PendingModeInvalid)?;
        if marker != VERSION_V6 || variant != 0 || evidence_count != count {
            return Err(EnvelopeError::PendingModeInvalid);
        }
        let ((_, mode), tail) = postcard::take_from_bytes::<(u16, PendingMode)>(rest)
            .map_err(|_| EnvelopeError::PendingModeInvalid)?;
        if !tail.is_empty() || !mode.valid_for(&manifest) {
            return Err(EnvelopeError::PendingModeInvalid);
        }
        Some(mode)
    } else {
        if !rest.is_empty() {
            return Err(EnvelopeError::ManifestTrailingBytes { len: rest.len() });
        }
        None
    };
    if canonical_manifest_bytes_for(&manifest, pending_mode.as_ref()) != bytes {
        return Err(EnvelopeError::ManifestNotCanonical);
    }
    Ok((manifest, pending_mode))
}

/// Walks the fixed manifest prefix to the image-count varint without allocating.
/// `None` means the bytes could not be scanned and the decoder should report.
fn scan_manifest_images(bytes: &[u8]) -> Result<Option<usize>, EnvelopeError> {
    let mut scan = Scan::new(bytes);
    let Some(_kind) = scan.varint() else {
        return Ok(None);
    };
    let Some(intent) = scan.varint() else {
        return Ok(None);
    };
    if intent == 1 {
        let Some(len) = scan.varint() else {
            return Ok(None);
        };
        check_string_len(len, ManifestField::LookSlug, MAX_SLUG_LEN)?;
        if !scan.skip(len) {
            return Ok(None);
        }
    }
    if intent == 2 {
        let Some(variant) = scan.varint() else {
            return Ok(None);
        };
        let limits: &[usize] = match variant {
            0 => &[
                MAX_FIRMWARE_ID_LEN,
                MAX_FIRMWARE_VERSION_LEN,
                MAX_LOOK_SLUG_LEN,
                MAX_LOOK_VERSION_LEN,
            ],
            1 => &[MAX_FIRMWARE_ID_LEN, MAX_FIRMWARE_VERSION_LEN],
            _ => return Ok(None),
        };
        for &max in limits {
            let Some(len) = scan.varint() else {
                return Ok(None);
            };
            check_string_len(len, ManifestField::CardIdentifier, max)?;
            if !scan.skip(len) {
                return Ok(None);
            }
        }
        if variant == 0 && !scan.skip(8) {
            return Ok(None);
        }
    }
    // render_class, then the monochrome_authorization option tag and payload
    if scan.varint().is_none() {
        return Ok(None);
    }
    let Some(authorization) = scan.varint() else {
        return Ok(None);
    };
    if authorization == 1 && scan.varint().is_none() {
        return Ok(None);
    }
    for (field, max) in [
        (ManifestField::Body, MAX_BODY_ID_LEN),
        (ManifestField::FirmwareVersion, MAX_FIRMWARE_LEN),
        (ManifestField::SimKey, MAX_SLUG_LEN),
    ] {
        let Some(len) = scan.varint() else {
            return Ok(None);
        };
        check_string_len(len, field, max)?;
        if !scan.skip(len) {
            return Ok(None);
        }
    }
    // community_snapshot_version
    if scan.varint().is_none() {
        return Ok(None);
    }
    let Some(controls) = scan.varint() else {
        return Ok(None);
    };
    if controls > bytes.len() as u64 {
        return Ok(None);
    }
    for _ in 0..controls {
        let Some(len) = scan.varint() else {
            return Ok(None);
        };
        check_string_len(len, ManifestField::ControlKey, MAX_SLUG_LEN)?;
        if !scan.skip(len) {
            return Ok(None);
        }
        if scan.varint().is_none() || scan.varint().is_none() {
            return Ok(None);
        }
    }
    let Some(images) = scan.varint() else {
        return Ok(None);
    };
    Ok(Some(usize::try_from(images).unwrap_or(usize::MAX)))
}

fn check_string_len(len: u64, field: ManifestField, max: usize) -> Result<(), EnvelopeError> {
    if len > max as u64 {
        return Err(EnvelopeError::ManifestStringTooLong {
            field,
            len: usize::try_from(len).unwrap_or(usize::MAX),
            max,
        });
    }
    Ok(())
}

struct Scan<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Scan<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn varint(&mut self) -> Option<u64> {
        let mut value = 0u64;
        for index in 0..10 {
            let byte = *self.bytes.get(self.pos)?;
            self.pos += 1;
            let payload = u64::from(byte & 0x7f);
            if index == 9 && payload > 1 {
                return None;
            }
            value |= payload << (7 * index);
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }

    fn skip(&mut self, len: u64) -> bool {
        let Ok(len) = usize::try_from(len) else {
            return false;
        };
        match self.pos.checked_add(len) {
            Some(end) if end <= self.bytes.len() => {
                self.pos = end;
                true
            }
            _ => false,
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    fn is_empty(&self) -> bool {
        self.pos == self.bytes.len()
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], EnvelopeError> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len());
        let Some(end) = end else {
            return Err(EnvelopeError::Truncated {
                needed: self.pos.saturating_add(len),
                len: self.bytes.len(),
            });
        };
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, EnvelopeError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, EnvelopeError> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, EnvelopeError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Result<u64, EnvelopeError> {
        let bytes = self.take(8)?;
        let mut array = [0u8; 8];
        array.copy_from_slice(bytes);
        Ok(u64::from_le_bytes(array))
    }

    fn u16_prefixed(
        &mut self,
        max: usize,
        too_long: impl Fn(usize, usize) -> EnvelopeError,
    ) -> Result<Vec<u8>, EnvelopeError> {
        let len = usize::from(self.u16()?);
        if len > max {
            return Err(too_long(len, max));
        }
        Ok(self.take(len)?.to_vec())
    }
}
