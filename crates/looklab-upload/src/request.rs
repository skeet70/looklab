// SPDX-License-Identifier: AGPL-3.0-or-later
//! Canonical request domains, digests and the session-key signature
//! ([docs/03 §2.3](../../../docs/03-data-model.md),
//! [docs/05 §2](../../../docs/05-trust-and-integrity.md)).
//!
//! One definition serves the server, the browser and `verify-payload`.

use crate::nonce::ManifestHash;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::de::Error as _;
use sha2::{Digest, Sha256};

/// The canonical action a request signs for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RequestDomain {
    Session,
    SessionRead,
    SessionRevokeOne,
    SessionRevoke,
    ContributionFeed,
    SendStatus,
    Withdraw,
    RenewSettingsRetention,
    Grant,
    RevokeGrant,
    Endorse,
    RevokeEndorsement,
    AdmitRoot,
    AdmitRootBound,
    PrepareRootContext,
    PendingRoots,
    RevokeRoot,
    Proposal,
    ProposalConfirmation,
    ProposalThread,
    FixtureUpload,
    WithdrawManualConfirmation,
    ModerateManualConfirmation,
    ModQueue,
    ModProposal,
    ModDecision,
    ModLook,
    ModBlock,
    ModCredentialEvidence,
    ModCredentialReview,
    ModMessage,
}

impl RequestDomain {
    pub const ALL: [Self; 31] = [
        Self::Session,
        Self::SessionRead,
        Self::SessionRevokeOne,
        Self::SessionRevoke,
        Self::ContributionFeed,
        Self::SendStatus,
        Self::Withdraw,
        Self::RenewSettingsRetention,
        Self::Grant,
        Self::RevokeGrant,
        Self::Endorse,
        Self::RevokeEndorsement,
        Self::AdmitRoot,
        Self::AdmitRootBound,
        Self::PrepareRootContext,
        Self::PendingRoots,
        Self::RevokeRoot,
        Self::Proposal,
        Self::ProposalConfirmation,
        Self::ProposalThread,
        Self::FixtureUpload,
        Self::WithdrawManualConfirmation,
        Self::ModerateManualConfirmation,
        Self::ModQueue,
        Self::ModProposal,
        Self::ModDecision,
        Self::ModLook,
        Self::ModBlock,
        Self::ModCredentialEvidence,
        Self::ModCredentialReview,
        Self::ModMessage,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::SessionRead => "session-read",
            Self::SessionRevokeOne => "session-revoke-one",
            Self::SessionRevoke => "session-revoke",
            Self::ContributionFeed => "contribution-feed",
            Self::SendStatus => "send-status",
            Self::Withdraw => "withdraw",
            Self::RenewSettingsRetention => "renew-settings-retention",
            Self::Grant => "grant",
            Self::RevokeGrant => "revoke-grant",
            Self::Endorse => "endorse",
            Self::RevokeEndorsement => "revoke-endorsement",
            Self::AdmitRoot => "admit-root",
            Self::AdmitRootBound => "admit-root-bound",
            Self::PrepareRootContext => "prepare-root-context",
            Self::PendingRoots => "pending-roots",
            Self::RevokeRoot => "revoke-root",
            Self::Proposal => "proposal",
            Self::ProposalConfirmation => "proposal-confirmation",
            Self::ProposalThread => "proposal-thread",
            Self::FixtureUpload => "fixture-upload",
            Self::WithdrawManualConfirmation => "withdraw-manual-confirmation",
            Self::ModerateManualConfirmation => "moderate-manual-confirmation",
            Self::ModQueue => "mod-queue",
            Self::ModProposal => "mod-proposal",
            Self::ModDecision => "mod-decision",
            Self::ModLook => "mod-look",
            Self::ModBlock => "mod-block",
            Self::ModCredentialEvidence => "mod-credential-evidence",
            Self::ModCredentialReview => "mod-credential-review",
            Self::ModMessage => "mod-message",
        }
    }
}

/// Length-prefixes each part so a payload cannot be ambiguous about its fields.
pub fn bind(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        out.extend_from_slice(&(part.len() as u64).to_be_bytes());
        out.extend_from_slice(part);
    }
    out
}

pub fn request_digest(domain: RequestDomain, payload: &[u8]) -> ManifestHash {
    let mut hasher = Sha256::new();
    hasher.update(b"looklab-request-v1:");
    hasher.update(domain.as_str().as_bytes());
    hasher.update(b":");
    hasher.update(payload);
    let digest = hasher.finalize();
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&digest);
    ManifestHash::from_bytes(bytes)
}

/// The length of an ECDSA P-256 signature as `r ‖ s`.
pub const SESSION_SIGNATURE_LEN: usize = 64;

/// An ECDSA P-256 signature by the session key, 64 bytes `r ‖ s`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SessionSignature([u8; SESSION_SIGNATURE_LEN]);

impl SessionSignature {
    pub const fn from_bytes(bytes: [u8; SESSION_SIGNATURE_LEN]) -> Self {
        Self(bytes)
    }

    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        let array: [u8; SESSION_SIGNATURE_LEN] = bytes.try_into().ok()?;
        Some(Self(array))
    }

    pub const fn as_bytes(&self) -> &[u8; SESSION_SIGNATURE_LEN] {
        &self.0
    }

    pub fn to_base64url(self) -> String {
        URL_SAFE_NO_PAD.encode(self.0)
    }

    pub fn from_base64url(value: &str) -> Option<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(value).ok()?;
        Self::from_slice(&bytes)
    }
}

impl core::fmt::Debug for SessionSignature {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("SessionSignature(..)")
    }
}

impl serde::Serialize for SessionSignature {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_base64url())
    }
}

impl<'de> serde::Deserialize<'de> for SessionSignature {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::from_base64url(&value)
            .ok_or_else(|| D::Error::custom("session signature is not 64 base64url bytes"))
    }
}

/// A session public key: the 65-byte uncompressed SEC1 point of a P-256 key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SessionPublicKey([u8; 65]);

impl SessionPublicKey {
    pub const LEN: usize = 65;

    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        let array: [u8; 65] = bytes.try_into().ok()?;
        if array[0] != 0x04 {
            return None;
        }
        Some(Self(array))
    }

    pub const fn as_bytes(&self) -> &[u8; 65] {
        &self.0
    }

    pub fn to_base64url(self) -> String {
        URL_SAFE_NO_PAD.encode(self.0)
    }

    pub fn from_base64url(value: &str) -> Option<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(value).ok()?;
        Self::from_slice(&bytes)
    }
}

impl core::fmt::Debug for SessionPublicKey {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("SessionPublicKey(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn domains_are_distinct_and_stable() {
        let mut seen = std::collections::BTreeSet::new();
        for domain in RequestDomain::ALL {
            assert!(seen.insert(domain.as_str()), "duplicate domain");
        }
        assert_eq!(RequestDomain::Session.as_str(), "session");
        assert_eq!(
            RequestDomain::ModCredentialEvidence.as_str(),
            "mod-credential-evidence"
        );
        assert_eq!(
            RequestDomain::ModCredentialReview.as_str(),
            "mod-credential-review"
        );
        assert_eq!(
            RequestDomain::WithdrawManualConfirmation.as_str(),
            "withdraw-manual-confirmation"
        );
    }

    #[test]
    fn digests_match_the_recorded_goldens() {
        // sha256("looklab-request-v1:proposal:abc")
        assert_eq!(
            hex(request_digest(RequestDomain::Proposal, b"abc").as_bytes()),
            "5d05c05477cbe7ef05d54ee395c02cec646a0e0c27235b27ed2dfbca7c8f85f0"
        );
        // sha256("looklab-request-v1:proposal-thread:{}")
        assert_eq!(
            hex(request_digest(RequestDomain::ProposalThread, b"{}").as_bytes()),
            "dfbeb93192d24890d7300c847de46718b2cc0b3bcc5f472a66fe7e4a26388540"
        );
        // sha256("looklab-request-v1:fixture-upload:")
        assert_eq!(
            hex(request_digest(RequestDomain::FixtureUpload, b"").as_bytes()),
            "9246b775ae9396d771c2238d3f7bd3ca04a7ba988e5dbc63e28b5bb61da42aad"
        );
    }

    #[test]
    fn root_context_approval_cannot_be_replayed_for_another_binding_or_pending() {
        let payload = |digest: &[u8]| bind(&[b"contribution", b"scope", b"reason", digest]);
        let ready = request_digest(RequestDomain::AdmitRootBound, &payload(b"binding-a"));
        assert_ne!(
            ready,
            request_digest(RequestDomain::AdmitRootBound, &payload(b"binding-b"))
        );
        assert_ne!(
            ready,
            request_digest(RequestDomain::AdmitRootBound, &payload(b""))
        );
        assert_ne!(
            request_digest(RequestDomain::AdmitRootBound, &payload(b"")),
            request_digest(
                RequestDomain::AdmitRoot,
                &bind(&[b"contribution", b"scope", b"reason"])
            )
        );
    }

    #[test]
    fn a_session_signature_round_trips_through_base64url() {
        let signature = SessionSignature::from_bytes([7; 64]);
        assert_eq!(
            SessionSignature::from_base64url(&signature.to_base64url()),
            Some(signature)
        );
        assert_eq!(SessionSignature::from_base64url("AAAA"), None);
    }

    #[test]
    fn a_session_public_key_must_be_an_uncompressed_point() {
        let mut bytes = [1u8; 65];
        bytes[0] = 0x04;
        assert!(SessionPublicKey::from_slice(&bytes).is_some());
        bytes[0] = 0x02;
        assert!(SessionPublicKey::from_slice(&bytes).is_none());
        assert!(SessionPublicKey::from_slice(&[4u8; 64]).is_none());
    }
}
