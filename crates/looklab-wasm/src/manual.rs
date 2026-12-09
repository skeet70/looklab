// SPDX-License-Identifier: AGPL-3.0-or-later
//! Canonical confirmation payloads and request bodies for the browser client.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use looklab_schema::{
    BodyId, CapabilityKey, ConfirmationScope, ControlObservation, MANUAL_CONFIRMATION_VERSION,
    ManualConfirmation, ManualUrl, ModeratorEvidence, ModeratorEvidenceKind,
    ModeratorFirmwareScope, ReportedFirmware, Sha256Hex,
};
use serde::Serialize;

use crate::error::FacadeError;
use looklab_upload::SessionSignature;

/// A confirmation together with the canonical bytes its attestation digest covers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct ManualConfirmationEnvelope {
    confirmation: ManualConfirmation,
}

impl ManualConfirmationEnvelope {
    pub fn canonical_bytes(&self) -> Vec<u8> {
        self.confirmation.canonical_bytes()
    }

    pub fn digest(&self) -> [u8; 32] {
        *self.confirmation.digest().as_bytes()
    }

    /// The body the confirmation endpoint accepts.
    ///
    /// # Errors
    /// A nonce that is not 32 bytes or a request that cannot be serialized.
    pub fn request_body(
        &self,
        nonce: &[u8],
        session_signature: SessionSignature,
        send_manifest: &[u8],
    ) -> Result<Vec<u8>, FacadeError> {
        let nonce: [u8; 32] = nonce
            .try_into()
            .map_err(|_| FacadeError::Input("nonce is not 32 bytes".to_owned()))?;
        Ok(looklab_upload::ManualConfirmationRequest {
            nonce: URL_SAFE_NO_PAD.encode(nonce),
            session_signature,
            send_manifest: URL_SAFE_NO_PAD.encode(send_manifest),
            confirmation: self.confirmation.clone(),
        }
        .canonical_bytes())
    }
}

/// Builds the canonical confirmation a send manifest binds by digest.
///
/// # Errors
/// Any structure rule violation.
pub fn build_manual_confirmation(
    camera: BodyId,
    camera_digest: Sha256Hex,
    firmware: ReportedFirmware,
    scope: ConfirmationScope,
    observations: Vec<ControlObservation>,
) -> Result<ManualConfirmationEnvelope, FacadeError> {
    let confirmation = ManualConfirmation {
        version: MANUAL_CONFIRMATION_VERSION,
        camera,
        camera_digest,
        firmware,
        scope,
        observations,
    };
    confirmation.validate_structure().map_err(|errors| {
        FacadeError::Input(
            errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "),
        )
    })?;
    Ok(ManualConfirmationEnvelope { confirmation })
}

/// The canonical withdrawal request body.
pub fn manual_withdraw_request(
    camera: &BodyId,
    nonce: &str,
    session_signature: SessionSignature,
) -> Result<Vec<u8>, FacadeError> {
    Ok(looklab_upload::ManualWithdrawalRequest {
        nonce: nonce.to_owned(),
        session_signature,
        camera: camera.clone(),
    }
    .canonical_bytes())
}

/// # Errors
/// A payload that is not a `ManualConfirmation`.
pub fn manual_confirmation_bytes(payload: &[u8]) -> Result<Vec<u8>, FacadeError> {
    let confirmation: ManualConfirmation = serde_json::from_slice(payload)?;
    Ok(confirmation.canonical_bytes())
}

/// # Errors
/// A payload that is not a `ManualConfirmation`.
pub fn manual_confirmation_digest(payload: &[u8]) -> Result<[u8; 32], FacadeError> {
    let confirmation: ManualConfirmation = serde_json::from_slice(payload)?;
    Ok(*confirmation.digest().as_bytes())
}

/// The canonical payload a moderator's passkey signs, with its request body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManualModerationEnvelope {
    moderation: looklab_upload::ManualModeration,
}

impl ManualModerationEnvelope {
    pub fn canonical_bytes(&self) -> Vec<u8> {
        self.moderation.canonical_bytes()
    }

    /// # Errors
    /// A request that cannot be serialized.
    pub fn request_body(
        &self,
        nonce: &str,
        session_signature: SessionSignature,
    ) -> Result<Vec<u8>, FacadeError> {
        Ok(serde_json::to_vec(&ModerationRequest {
            nonce,
            session_signature,
            definition_digest: &self.moderation.definition_digest,
            confirmed: self.moderation.confirmed,
            evidence: ModerationEvidenceRequest {
                kind: self.moderation.evidence.kind,
                url: self.moderation.evidence.url.as_ref(),
                description: &self.moderation.evidence.description,
                firmware_scope: &self.moderation.evidence.firmware_scope,
            },
        })?)
    }
}

#[derive(Serialize)]
struct ModerationRequest<'a> {
    nonce: &'a str,
    session_signature: SessionSignature,
    definition_digest: &'a Sha256Hex,
    confirmed: bool,
    evidence: ModerationEvidenceRequest<'a>,
}

#[derive(Serialize)]
struct ModerationEvidenceRequest<'a> {
    kind: ModeratorEvidenceKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<&'a ManualUrl>,
    description: &'a str,
    firmware_scope: &'a ModeratorFirmwareScope,
}

/// Builds the payload a moderator signs for one documented control.
pub fn build_manual_moderation(
    camera: BodyId,
    key: CapabilityKey,
    definition_digest: Sha256Hex,
    confirmed: bool,
    evidence: ModeratorEvidence,
) -> ManualModerationEnvelope {
    ManualModerationEnvelope {
        moderation: looklab_upload::ManualModeration {
            camera,
            key,
            definition_digest,
            confirmed,
            evidence,
        },
    }
}
