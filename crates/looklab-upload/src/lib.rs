// SPDX-License-Identifier: AGPL-3.0-or-later
//! Canonical upload envelope, batch manifest, WebAuthn structure checks and
//! Argon2id proof-of-work.
//!
//! The same code produces the envelope in `looklab-wasm`, parses it strictly in
//! `looklab-server`, and reproduces it in `looklab-cli verify-payload`
//! ([docs/03 §2.3](../../docs/03-data-model.md),
//! [docs/05 §9](../../docs/05-trust-and-integrity.md),
//! [docs/06 §5](../../docs/06-privacy-and-payload.md)).

mod confirmation;
mod envelope;
pub mod ids;
mod manifest;
mod metadata;
mod moderation;
mod nonce;
mod pow;
mod request;
mod send;
pub mod webauthn;

pub use confirmation::{ManualConfirmationRequest, ManualWithdrawalRequest};
pub use envelope::{
    DEFAULT_MAX_BLOB_BYTES, DEFAULT_MAX_BODY_BYTES, DEFAULT_MAX_IMAGES, DEFAULT_MAX_MANIFEST_BYTES,
    Envelope, EnvelopeError, EnvelopeParts, EnvelopeV4, Limits, MAGIC, ManifestField, VERSION,
    VERSION_V4, VERSION_V6, encode_envelope, encode_envelope_versioned, parse_envelope_strict,
    parse_envelope_v4, parse_manifest_versioned, peek_nonce,
};
pub use ids::{
    BodyId, CardDeclaration, CommunitySnapshotVersion, ContributionKind, ControlEntry, ControlKey,
    ControlSettings, FirmwareVersionString, IdError, Intent, LookSlug, SettingSource,
    SettingsError, SimKey, StepIndex,
};
pub use looklab_meta::{
    DrPriorityEvidence, FirmwareId, FirmwareVersion, RawSerial, RenderTag, RenderTagError,
    SerialHmac, SerialHmacKey, parse_render_tag,
};
pub use looklab_samples::RerenderGroupId;
pub use manifest::{
    BatchManifest, BlobKind, IntentError, ManifestImage, MonochromeAuthorization, PendingMode,
    RenderClass, RenderClassError, SettingReach, SettingsSourceError, SimSelection,
    canonical_manifest_bytes, canonical_manifest_bytes_for, manifest_hash, manifest_hash_bytes,
    validate_setting_sources,
};
pub use metadata::{
    BadMonth, CaptureMonth, DynamicRange, DynamicRangeSetting, EffectStrength, FilmMode,
    GrainRoughness, GrainSize, LookSettings, MagentaGreen, ManifestMetadata, MetadataError,
    MetadataField, MonochromeFilter, NoiseReduction, Saturation, Sharpness, Tagged, WarmCool,
    WhiteBalanceFineTune, WhiteBalanceMode, WhiteBalanceMultipliers, WhiteBalanceShift,
};
pub use moderation::ManualModeration;
pub use nonce::{AttestationHash, Challenge, ManifestHash, Nonce, SendManifestHash};
pub use pow::{POW_K, PowError, PowParams, PowSolutions, solve, verify};
pub use request::{
    RequestDomain, SESSION_SIGNATURE_LEN, SessionPublicKey, SessionSignature, bind, request_digest,
};
pub use send::{
    DEFAULT_MAX_ATTESTATIONS, DEFAULT_MAX_BATCHES, SEND_MANIFEST_VERSION, SendAttestationReceipt,
    SendAttestationStatus, SendBatchReceipt, SendBatchStatus, SendManifest, SendManifestError,
    SendState, SendStatus, canonical_send_manifest_bytes, send_manifest_hash,
};
pub use webauthn::{
    ClientDataExtra, ExpectedAssertion, ExtensionEntry, Extensions, ReviewValue,
    SignatureAlgorithm, StructuralError, StructuralVerdict, TopOriginReview, WebAuthnAssertion,
    check_structure,
};
