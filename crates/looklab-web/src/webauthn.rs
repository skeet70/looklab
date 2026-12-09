// SPDX-License-Identifier: AGPL-3.0-or-later
//! Passkey creation, batch assertions and the upload request ([docs/06 §3-§4](../../../docs/06-privacy-and-payload.md)).

use gloo_net::http::Request;
use js_sys::{Array, Function, Object, Promise, Reflect, Uint8Array};
use serde::Deserialize;
use serde_json::Value;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use looklab_upload::{
    Challenge, Nonce, RequestDomain, SendManifestHash, SendStatus, SessionSignature, request_digest,
};

use crate::base::{api_path, api_url};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialId(Vec<u8>);

impl core::ops::Deref for CredentialId {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// The WebAuthn relying-party ID the server signs challenges for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpId(String);

impl RpId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RpId {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let valid = !value.is_empty()
            && value.len() <= 253
            && !value.starts_with('.')
            && !value.ends_with('.')
            && !value.contains("..")
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'));
        if valid {
            Ok(Self(value))
        } else {
            Err("invalid relying-party id".to_owned())
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct NonceReply {
    pub nonce: [u8; 32],
    pub expires_in_seconds: u64,
    pub rp_id: RpId,
    pub pow: Option<PowParameters>,
    pub upload_versions: Vec<u16>,
}

/// What one authorized JSON action carries besides its own fields.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionSignature {
    pub nonce: String,
    pub session_signature: SessionSignature,
    pub challenge: [u8; 32],
    pub pow: Option<PowParameters>,
}

/// One passkey assertion, which only sign-in makes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasskeyAssertion {
    pub credential_id: Vec<u8>,
    pub authenticator_data: Vec<u8>,
    pub client_data_json: Vec<u8>,
    pub signature: Vec<u8>,
}

/// The header a bodyless request carries its session-key signature in.
pub const SIGNATURE_HEADER: &str = "X-Looklab-Signature";

/// The header a bodyless request carries the signed Unix time in.
pub const SIGNATURE_TIME_HEADER: &str = "X-Looklab-Time";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PowParameters {
    pub memory_kib: u32,
    pub iterations: u32,
    pub difficulty_bits_per_image: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadReply {
    pub contribution_id: String,
}

#[derive(Deserialize)]
struct NonceWire {
    nonce: String,
    expires_in_seconds: u64,
    rp_id: String,
    #[serde(default)]
    pow: Option<PowWire>,
    #[serde(default)]
    upload_versions: Vec<u16>,
}

#[derive(Deserialize)]
struct PowWire {
    memory_kib: u32,
    iterations: u32,
    difficulty_bits_per_image: f64,
}

/// # Errors
/// Reports a server or browser failure while issuing the nonce.
pub async fn fetch_nonce() -> Result<NonceReply, String> {
    let response = Request::post(&api_url("/api/nonce"))
        .header("Content-Type", "application/json")
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.ok() {
        return Err(format!("nonce: HTTP {}", response.status()));
    }
    let wire: NonceWire = response.json().await.map_err(|error| error.to_string())?;
    let bytes = decode_base64url(&wire.nonce).ok_or_else(|| "nonce: not base64url".to_owned())?;
    let nonce: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "nonce: not 32 bytes".to_owned())?;
    Ok(NonceReply {
        nonce,
        expires_in_seconds: wire.expires_in_seconds,
        rp_id: RpId::try_from(wire.rp_id).map_err(|_| "nonce: invalid relying-party id")?,
        pow: wire.pow.map(|pow| PowParameters {
            memory_kib: pow.memory_kib,
            iterations: pow.iterations,
            difficulty_bits_per_image: pow.difficulty_bits_per_image,
        }),
        upload_versions: if wire.upload_versions.is_empty() {
            vec![5]
        } else {
            wire.upload_versions
        },
    })
}

pub async fn create_profile(
    display_name: Option<DisplayHandle>,
) -> Result<CredentialId, SignInError> {
    let response = Request::post(&api_url("/api/passkey/register/start"))
        .header("Content-Type", "application/json")
        .body(Some(JsValue::from_str(
            &serde_json::json!({ "display_handle": display_name }).to_string(),
        )))
        .map_err(|_| SignInError::Registration)?
        .send()
        .await
        .map_err(|_| SignInError::Network)?;
    if !response.ok() {
        return Err(SignInError::Registration);
    }
    let start: Value = response
        .json()
        .await
        .map_err(|_| SignInError::InvalidResponse)?;
    let handle = start
        .get("handle")
        .and_then(Value::as_str)
        .ok_or(SignInError::InvalidResponse)?
        .to_owned();
    let options = start.get("options").ok_or(SignInError::InvalidResponse)?;
    let options =
        js_sys::JSON::parse(&options.to_string()).map_err(|_| SignInError::InvalidResponse)?;
    patch_creation_options(&options).map_err(|_| SignInError::InvalidResponse)?;

    let credential = call_credentials(CredentialMethod::Create, &options)
        .await
        .map_err(|_| SignInError::Prompt)?;
    let credential_json =
        credential_to_json(&credential).map_err(|_| SignInError::InvalidResponse)?;
    let body = serde_json::json!({ "handle": handle, "credential": credential_json });
    let response = Request::post(&api_url("/api/passkey/register/finish"))
        .header("Content-Type", "application/json")
        .body(Some(JsValue::from_str(&body.to_string())))
        .map_err(|_| SignInError::Registration)?
        .send()
        .await
        .map_err(|_| SignInError::Network)?;
    if !response.ok() {
        return Err(SignInError::Registration);
    }
    let raw_id = credential_json
        .get("rawId")
        .and_then(Value::as_str)
        .ok_or(SignInError::InvalidResponse)?;
    let id = decode_base64url(raw_id).ok_or(SignInError::InvalidResponse)?;
    crate::idb::put(crate::idb::StorageKey::PENDING_PROFILE, raw_id)
        .await
        .map_err(|_| SignInError::Storage)?;
    Ok(CredentialId(id))
}

/// Asks the passkey for one assertion over `challenge`.
///
/// # Errors
/// Reports a WebAuthn failure or a malformed assertion.
pub async fn passkey_assertion(
    challenge: &[u8],
    credential_id: Option<&[u8]>,
    rp_id: &RpId,
) -> Result<PasskeyAssertion, String> {
    let public_key = Object::new();
    set(&public_key, "challenge", &Uint8Array::from(challenge))?;
    set(&public_key, "rpId", &JsValue::from_str(rp_id.as_str()))?;
    // The server rejects an assertion without the user-verified flag.
    set(
        &public_key,
        "userVerification",
        &JsValue::from_str("required"),
    )?;
    set(&public_key, "timeout", &JsValue::from_f64(60_000.0))?;
    if let Some(credential_id) = credential_id {
        let allow = Array::new();
        let descriptor = Object::new();
        set(&descriptor, "type", &JsValue::from_str("public-key"))?;
        set(&descriptor, "id", &Uint8Array::from(credential_id))?;
        allow.push(&descriptor);
        set(&public_key, "allowCredentials", &allow)?;
    }
    let options = Object::new();
    set(&options, "publicKey", &public_key)?;

    let credential = call_credentials(CredentialMethod::Get, &options.into()).await?;
    let json = credential_to_json(&credential)?;
    assertion_from_json(&json)
}

/// Signs one action with the session key over a fresh single-use nonce.
///
/// # Errors
/// Reports a missing session, a server failure while issuing the nonce, or an
/// unavailable session key.
pub async fn authorized_json(
    domain: RequestDomain,
    payload: &[u8],
) -> Result<ActionSignature, String> {
    let nonce = fetch_nonce().await?;
    let challenge = Challenge::new(
        &Nonce::from_bytes(nonce.nonce),
        &request_digest(domain, payload),
    );
    let session_signature = crate::session_key::sign(challenge.as_bytes()).await?;
    Ok(ActionSignature {
        nonce: encode_base64url(&nonce.nonce),
        session_signature,
        challenge: *challenge.as_bytes(),
        pow: nonce.pow,
    })
}

/// Signs the send challenge the module reports, for the upload envelope.
///
/// # Errors
/// Reports an unavailable session key.
pub async fn sign_challenge(challenge: &[u8; 32]) -> Result<SessionSignature, String> {
    crate::session_key::sign(challenge).await
}

impl ActionSignature {
    /// The JSON request this signature authorizes.
    ///
    /// # Errors
    /// Reports a missing session or an unserializable body.
    pub async fn post<T: serde::Serialize>(&self, path: &str, body: &T) -> Result<Request, String> {
        let token = stored_token().await?;
        Request::post(path)
            .header("Authorization", &format!("Bearer {}", token.as_str()))
            .json(body)
            .map_err(|error| error.to_string())
    }

    /// The request for a body the module already serialized.
    ///
    /// # Errors
    /// Reports a missing session.
    pub async fn post_bytes(&self, path: &str, body: &[u8]) -> Result<Request, String> {
        let token = stored_token().await?;
        Request::post(path)
            .header("Authorization", &format!("Bearer {}", token.as_str()))
            .header("Content-Type", "application/json")
            .body(Some(JsValue::from(Uint8Array::from(body))))
            .map_err(|error| error.to_string())
    }
}

/// A bodyless request whose signature covers the method, the path and the
/// current Unix time, so a recorded signature cannot be replayed later.
///
/// # Errors
/// Reports a missing session or an unavailable session key.
pub async fn signed_bodyless(
    method: &str,
    path: &str,
    domain: RequestDomain,
) -> Result<Request, String> {
    let (text, pair) = crate::idb::session_bundle().await?;
    let text = text.ok_or_else(|| "Sign in to continue.".to_owned())?;
    let pair = pair.ok_or_else(|| "Sign in again to continue.".to_owned())?;
    let session: Session =
        serde_json::from_str(&text).map_err(|_| "Sign in again to continue.".to_owned())?;
    signed_bodyless_with_pair(method, path, domain, &session.status_token, &pair).await
}

async fn signed_bodyless_with_pair(
    method: &str,
    path: &str,
    domain: RequestDomain,
    token: &StatusToken,
    pair: &JsValue,
) -> Result<Request, String> {
    let url = api_url(path);
    let signed_path = api_path(path);
    let time = format!("{}", (js_sys::Date::now() / 1000.0) as i64);
    let digest = request_digest(
        domain,
        &looklab_upload::bind(&[method.as_bytes(), signed_path.as_bytes(), time.as_bytes()]),
    );
    let signature = crate::session_key::sign_with_pair(pair, digest.as_bytes()).await?;
    let builder = match method {
        "GET" => Request::get(&url),
        "DELETE" => Request::delete(&url),
        _ => Request::post(&url),
    };
    builder
        .header("Authorization", &format!("Bearer {}", token.as_str()))
        .header(SIGNATURE_HEADER, &signature.to_base64url())
        .header(SIGNATURE_TIME_HEADER, &time)
        .build()
        .map_err(|error| error.to_string())
}

/// # Errors
/// Reports a missing session or an unavailable session key.
pub async fn signed_get(path: &str, domain: RequestDomain) -> Result<Request, String> {
    signed_bodyless("GET", path, domain).await
}

/// A single in-memory token/key binding, captured before sending. A concurrent
/// sign-in in another tab cannot replace the credential mid-send.
pub struct SendSession {
    token: StatusToken,
    pair: JsValue,
}

impl SendSession {
    /// # Errors
    /// Reports a missing session or a session that changed since sign-in.
    pub async fn capture(expected: &Session) -> Result<Self, String> {
        let (text, pair) = crate::idb::session_bundle().await?;
        let text = text.ok_or_else(|| "Sign in to continue.".to_owned())?;
        let pair = pair.ok_or_else(|| "Sign in again to continue.".to_owned())?;
        let session: Session =
            serde_json::from_str(&text).map_err(|_| "Sign in again to continue.".to_owned())?;
        if session.status_token != expected.status_token {
            return Err("The signed-in profile changed. Please sign in again.".to_owned());
        }
        Ok(Self {
            token: session.status_token,
            pair,
        })
    }

    /// # Errors
    /// Reports authentication, network or reconciliation failures.
    pub async fn status(
        &self,
        nonce: &Nonce,
        manifest_hash: &SendManifestHash,
    ) -> Result<SendStatus, String> {
        let path = format!("/api/send-status/{nonce:?}/{manifest_hash:?}");
        let response = signed_bodyless_with_pair(
            "GET",
            &path,
            RequestDomain::SendStatus,
            &self.token,
            &self.pair,
        )
        .await?
        .send()
        .await
        .map_err(|error| error.to_string())?;
        if !response.ok() {
            if matches!(response.status(), 401 | 403) {
                return Err(
                    "Sign in again with the profile that approved this contribution.".to_owned(),
                );
            }
            return Err(format!(
                "Could not reconcile send status (HTTP {}).",
                response.status()
            ));
        }
        response.json().await.map_err(|error| error.to_string())
    }

    /// # Errors
    /// Reports an unavailable session key.
    pub async fn sign_challenge(&self, challenge: &[u8; 32]) -> Result<SessionSignature, String> {
        crate::session_key::sign_with_pair(&self.pair, challenge).await
    }

    /// # Errors
    /// Reports a server rejection of the envelope.
    pub async fn upload_envelope(&self, envelope: &[u8]) -> Result<UploadReply, UploadError> {
        upload_envelope_with_token(envelope, &self.token).await
    }

    /// # Errors
    /// Reports a server rejection or malformed request.
    pub async fn submit_manual_confirmation(
        &self,
        body: &[u8],
    ) -> Result<looklab_schema::ManualConfirmationSubmission, String> {
        crate::data::submit_manual_confirmation_with_token(body, &self.token).await
    }
}

/// The token of the stored session.
///
/// # Errors
/// Reports a missing session.
pub async fn stored_token() -> Result<StatusToken, String> {
    let text = crate::idb::get(crate::idb::StorageKey::SESSION)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Sign in to continue.".to_owned())?;
    let session: Session =
        serde_json::from_str(&text).map_err(|_| "Sign in again to continue.".to_owned())?;
    Ok(session.status_token)
}

/// Whether a response means the session must be established again.
pub fn session_ended(status: u16) -> bool {
    status == 401 || status == 403 || status == 404
}

pub async fn stored_credential() -> Result<CredentialId, SignInError> {
    let text = crate::idb::get(crate::idb::StorageKey::CREDENTIAL)
        .await
        .map_err(|_| SignInError::Storage)?
        .ok_or(SignInError::MissingCredential)?;
    decode_base64url(&text)
        .filter(|bytes| !bytes.is_empty())
        .map(CredentialId)
        .ok_or(SignInError::MissingCredential)
}

pub async fn require_signed_in(session: crate::session::SessionContext) -> Result<(), String> {
    session
        .require_profile()
        .await
        .map(|_| ())
        .ok_or_else(|| "Sign-in was cancelled.".to_owned())
}

#[derive(Clone, PartialEq, Eq, serde::Serialize)]
#[serde(transparent)]
pub struct StatusToken(String);

impl StatusToken {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for StatusToken {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match decode_base64url(&value) {
            Some(bytes) if bytes.len() == 32 => Ok(Self(value)),
            _ => Err("invalid status token".to_owned()),
        }
    }
}

impl core::fmt::Debug for StatusToken {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("StatusToken(..)")
    }
}

impl<'de> Deserialize<'de> for StatusToken {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_from(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(transparent)]
pub struct DisplayHandle(String);

impl DisplayHandle {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for DisplayHandle {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty() || value.chars().count() > 64 || value.chars().any(char::is_control) {
            return Err(
                "Choose a display name of up to 64 characters, without control characters."
                    .to_owned(),
            );
        }
        Ok(Self(value))
    }
}

impl<'de> Deserialize<'de> for DisplayHandle {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_from(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRole {
    Moderator,
    Admin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionTier {
    New,
    Endorsed,
    Seeder,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct Session {
    pub status_token: StatusToken,
    pub expires_at: i64,
    pub roles: Vec<SessionRole>,
    pub tier: SessionTier,
    pub display_handle: Option<DisplayHandle>,
}

impl Session {
    /// Whether the server-reported expiry has already passed.
    pub fn expired(&self) -> bool {
        let now = (js_sys::Date::now() / 1000.0) as i64;
        self.expires_at <= now
    }
}

#[derive(Clone, Copy, Debug)]
pub enum SignInError {
    Prompt,
    Nonce,
    UnknownPasskey,
    Network,
    Registration,
    Work,
    Rejected,
    InvalidResponse,
    MissingCredential,
    Expired,
    ClockSkew,
    Storage,
}

impl core::fmt::Display for SignInError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(match self {
            Self::Prompt => "The passkey prompt did not finish. Try again and choose the device where you saved your passkey.",
            Self::Nonce => "Couldn't prepare sign-in. Check your connection and try again.",
            Self::UnknownPasskey => "We don't recognise that passkey. Create a profile instead?",
            Self::Network => "Couldn't reach looklab. Check your connection and try again.",
            Self::Registration => "Couldn't create your profile. Try again, or use a different passkey store.",
            Self::Work => "Couldn't prepare your new profile. Try again on this device.",
            Self::Rejected => "Sign-in was not accepted. Try again with your profile's passkey.",
            Self::InvalidResponse => "looklab returned an unreadable response. Try again later.",
            Self::MissingCredential => "Sign out here, then sign in with your profile's passkey before continuing.",
            Self::Expired => "This sign-in link no longer works. Sign in with your passkey instead.",
            Self::ClockSkew => "Your device's clock is more than two minutes away from looklab's. Set the date and time to automatic, then reload this page.",
            Self::Storage => "This browser couldn't remember your sign-in. Allow site storage and try again.",
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum SessionErrorCode {
    CredentialUnknown,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct SessionErrorReply {
    error: SessionErrorCode,
}

#[derive(Deserialize)]
struct ErrorReply {
    error: String,
}

/// The server's error code for a rejected request, without consuming successful replies.
async fn error_code(response: &gloo_net::http::Response) -> Option<String> {
    if response.ok() {
        return None;
    }
    response
        .json::<ErrorReply>()
        .await
        .ok()
        .map(|reply| reply.error)
}

/// Whether the server refused the request because the device clock is off.
pub async fn clock_skew(response: &gloo_net::http::Response) -> bool {
    error_code(response).await.as_deref() == Some("CLOCK_SKEW")
}

/// # Errors
/// Reports a server rejection, an unavailable session key or a WebAuthn failure.
pub async fn sign_in(selected: Option<&CredentialId>) -> Result<Session, SignInError> {
    let pair = crate::session_key::generate()
        .await
        .map_err(|_| SignInError::Storage)?;
    let public_key = crate::session_key::public_key_of(&pair)
        .await
        .map_err(|_| SignInError::Storage)?;
    let pending = crate::idb::get(crate::idb::StorageKey::PENDING_PROFILE)
        .await
        .map_err(|_| SignInError::Storage)?;
    let nonce = fetch_nonce().await.map_err(|_| SignInError::Nonce)?;
    let digest = request_digest(RequestDomain::Session, &[]);
    let challenge = Challenge::for_sign_in(
        &Nonce::from_bytes(nonce.nonce),
        &digest,
        public_key.as_bytes(),
    );
    let assertion = passkey_assertion(challenge.as_bytes(), selected.map(|id| &**id), &nonce.rp_id)
        .await
        .map_err(|_| SignInError::Prompt)?;
    let credential_id = encode_base64url(&assertion.credential_id);
    let pending_profile = pending.as_deref() == Some(credential_id.as_str());
    let pow = if pending_profile {
        Some(
            crate::data::solve_pow(
                *challenge.as_bytes(),
                nonce.pow.unwrap_or_else(crate::data::default_parameters),
            )
            .await
            .map_err(|_| SignInError::Work)?,
        )
    } else {
        None
    };
    #[derive(serde::Serialize)]
    struct SessionRequest<'a> {
        nonce: &'a str,
        credential_id: &'a str,
        authenticator_data: String,
        client_data_json: String,
        signature: String,
        public_key: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pow: Option<Vec<u64>>,
    }
    let response = Request::post(&api_url("/api/session"))
        .json(&SessionRequest {
            nonce: &encode_base64url(&nonce.nonce),
            credential_id: &credential_id,
            authenticator_data: encode_base64url(&assertion.authenticator_data),
            client_data_json: encode_base64url(&assertion.client_data_json),
            signature: encode_base64url(&assertion.signature),
            public_key: public_key.to_base64url(),
            pow,
        })
        .map_err(|_| SignInError::InvalidResponse)?
        .send()
        .await
        .map_err(|_| SignInError::Network)?;
    if !response.ok() {
        return Err(match response.json::<SessionErrorReply>().await {
            Ok(reply) if matches!(reply.error, SessionErrorCode::CredentialUnknown) => {
                SignInError::UnknownPasskey
            }
            _ => SignInError::Rejected,
        });
    }
    let session: Session = response
        .json()
        .await
        .map_err(|_| SignInError::InvalidResponse)?;
    let serialized = serde_json::to_string(&session).map_err(|_| SignInError::Storage)?;
    crate::idb::store_session(
        &serialized,
        &pair,
        &credential_id,
        pending_profile.then_some(crate::idb::StorageKey::PENDING_PROFILE),
    )
    .await
    .map_err(|_| SignInError::Storage)?;
    Ok(session)
}

/// # Errors
/// Reports a missing or expired session, or a server failure.
pub async fn restore_session() -> Result<Session, SignInError> {
    let request = signed_get("/api/session", RequestDomain::SessionRead)
        .await
        .map_err(|_| SignInError::Storage)?;
    let response = request.send().await.map_err(|_| SignInError::Network)?;
    if !response.ok() {
        if error_code(&response).await.as_deref() == Some("CLOCK_SKEW") {
            return Err(SignInError::ClockSkew);
        }
        return Err(if session_ended(response.status()) {
            SignInError::Expired
        } else {
            SignInError::Rejected
        });
    }
    response
        .json()
        .await
        .map_err(|_| SignInError::InvalidResponse)
}

/// Revokes this browser's session only.
///
/// # Errors
/// Reports a server rejection or an unavailable session key.
pub async fn revoke_session(text: &str, pair: &JsValue) -> Result<(), SignInError> {
    let session: Session = serde_json::from_str(text).map_err(|_| SignInError::Storage)?;
    let request = signed_bodyless_with_pair(
        "DELETE",
        "/api/session",
        RequestDomain::SessionRevokeOne,
        &session.status_token,
        pair,
    )
    .await
    .map_err(|_| SignInError::Storage)?;
    let response = request.send().await.map_err(|_| SignInError::Network)?;
    if !response.ok() {
        if error_code(&response).await.as_deref() == Some("CLOCK_SKEW") {
            return Err(SignInError::ClockSkew);
        }
        return Err(SignInError::Rejected);
    }
    Ok(())
}

/// Revokes every session of this credential.
///
/// # Errors
/// Reports a server rejection or an unavailable session key.
pub async fn sign_out_everywhere(text: &str, pair: &JsValue) -> Result<(), SignInError> {
    let session: Session = serde_json::from_str(text).map_err(|_| SignInError::Storage)?;
    let request = signed_bodyless_with_pair(
        "POST",
        "/api/session/revoke",
        RequestDomain::SessionRevoke,
        &session.status_token,
        pair,
    )
    .await
    .map_err(|_| SignInError::Storage)?;
    let response = request.send().await.map_err(|_| SignInError::Network)?;
    if !response.ok() {
        if error_code(&response).await.as_deref() == Some("CLOCK_SKEW") {
            return Err(SignInError::ClockSkew);
        }
        return Err(SignInError::Rejected);
    }
    Ok(())
}

/// Why the server refused an upload envelope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UploadError {
    /// The server no longer accepts this page's envelope layout.
    ReloadRequired,
    RateLimited(UploadThrottle),
    NonceExpired,
    BatchRejected(BatchRejection),
    Rejected(String),
}

/// The server's transient upload limit, distinct from a spent batch attempt budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadThrottleScope {
    Global,
    Credential,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadThrottle {
    pub scope: UploadThrottleScope,
    pub retry_after_seconds: u32,
}

impl UploadThrottle {
    pub fn message(self) -> String {
        let reason = match self.scope {
            UploadThrottleScope::Global => "The contribution server is busy",
            UploadThrottleScope::Credential => "Your profile's contribution rate limit was reached",
            UploadThrottleScope::Unknown => "A temporary upload rate limit was reached",
        };
        format!(
            "{reason}. Waiting {} seconds before retrying…",
            self.retry_after_seconds
        )
    }
}

/// A server validation failure specific to an immutable photo batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum BatchRejection {
    SchemaInvalid,
    SpatialNotTolerated,
    NoFirmwareEpoch,
    UnknownSimulation,
    UnknownControl,
    SettingOutOfRange,
    MissingSetting,
    SettingWithoutMapping,
    ChangedPhysicalValue,
    PriorityOverride,
    RenderMappingInvalid,
    BodyUnknown,
    RenderClassMismatch,
    BatchAttemptsExhausted,
}

impl BatchRejection {
    pub fn message(self) -> &'static str {
        match self {
            Self::SchemaInvalid => {
                "SCHEMA_INVALID: the server did not accept this batch's camera settings or metadata."
            }
            Self::SpatialNotTolerated => {
                "SCHEMA_INVALID (SPATIAL_NOT_TOLERATED): a spatial camera setting such as Clarity is outside the values accepted for pointwise colour modelling."
            }
            Self::NoFirmwareEpoch => {
                "SCHEMA_INVALID (NO_FIRMWARE_EPOCH): the camera firmware version has no matching schema."
            }
            Self::UnknownSimulation => {
                "SCHEMA_INVALID (UNKNOWN_SIMULATION): the film simulation is not recognized for this firmware."
            }
            Self::UnknownControl => {
                "SCHEMA_INVALID (UNKNOWN_CONTROL): this batch contains an unrecognized camera control."
            }
            Self::SettingOutOfRange => {
                "SCHEMA_INVALID (SETTING_OUT_OF_RANGE): a camera setting is outside the accepted range."
            }
            Self::MissingSetting => {
                "SCHEMA_INVALID (MISSING_SETTING): a required camera setting is absent."
            }
            Self::SettingWithoutMapping => {
                "SCHEMA_INVALID (SETTING_WITHOUT_MAPPING): camera settings were supplied without an available mapping."
            }
            Self::ChangedPhysicalValue => {
                "SCHEMA_INVALID (CHANGED_PHYSICAL_VALUE): a setting's declared value does not match the schema."
            }
            Self::PriorityOverride => {
                "SCHEMA_INVALID (PRIORITY_OVERRIDE): a setting conflicts with dynamic range priority."
            }
            Self::RenderMappingInvalid => {
                "SCHEMA_INVALID (RENDER_MAPPING_INVALID): the render settings do not match the camera mapping."
            }
            Self::BodyUnknown => "BODY_UNKNOWN: the server did not recognize this batch's camera.",
            Self::RenderClassMismatch => {
                "RENDER_CLASS_MISMATCH: the server did not accept this batch's render class."
            }
            Self::BatchAttemptsExhausted => {
                "BATCH_ATTEMPTS_EXHAUSTED: this batch has reached the attempt limit for its current send. Retry rejected batches after the original send expires."
            }
        }
    }
}

impl UploadError {
    pub fn message(&self) -> String {
        match self {
            Self::ReloadRequired => {
                "This page or camera settings snapshot is out of date. Reload to reconcile your send; prepare only any remaining photos again if required."
                    .to_owned()
            }
            Self::RateLimited(throttle) => throttle.message(),
            Self::NonceExpired => "This send's nonce expired.".to_owned(),
            Self::BatchRejected(reason) => reason.message().to_owned(),
            Self::Rejected(message) => message.clone(),
        }
    }

    pub fn requires_reload(&self) -> bool {
        matches!(self, Self::ReloadRequired)
    }

    pub fn throttle(&self) -> Option<UploadThrottle> {
        match self {
            Self::RateLimited(throttle) => Some(*throttle),
            _ => None,
        }
    }

    pub fn is_nonce_expired(&self) -> bool {
        matches!(self, Self::NonceExpired)
    }

    pub fn batch_rejection(&self) -> Option<BatchRejection> {
        match self {
            Self::BatchRejected(reason) => Some(*reason),
            _ => None,
        }
    }
}

fn upload_error(status: u16, body: &str, retry_after: Option<&str>) -> UploadError {
    let response = serde_json::from_str::<serde_json::Value>(body).ok();
    let code = response
        .as_ref()
        .and_then(|value| value.get("error")?.as_str());
    if response
        .as_ref()
        .and_then(|value| value.get("action")?.as_str())
        == Some("reload_and_prepare")
        || status == 426
        || matches!(
            code,
            Some("ENVELOPE_VERSION_UNSUPPORTED" | "SNAPSHOT_TOO_OLD")
        )
    {
        return UploadError::ReloadRequired;
    }
    if status == 429 {
        let scope = match (
            code,
            response
                .as_ref()
                .and_then(|value| value.get("reason")?.as_str()),
        ) {
            (Some("RATE_LIMITED"), Some("UPLOAD_GLOBAL_LIMIT")) => UploadThrottleScope::Global,
            (Some("RATE_LIMITED"), Some("UPLOAD_CREDENTIAL_LIMIT")) => {
                UploadThrottleScope::Credential
            }
            _ => UploadThrottleScope::Unknown,
        };
        let retry_after_seconds = retry_after
            .and_then(|text| text.trim().parse::<u32>().ok())
            .filter(|&seconds| seconds > 0)
            .unwrap_or(5);
        return UploadError::RateLimited(UploadThrottle {
            scope,
            retry_after_seconds,
        });
    }
    if status == 409 && code == Some("BATCH_ATTEMPTS_EXHAUSTED") {
        return UploadError::BatchRejected(BatchRejection::BatchAttemptsExhausted);
    }
    if matches!(code, Some("NONCE_EXPIRED" | "SEND_EXPIRED")) {
        return UploadError::NonceExpired;
    }
    if code == Some("SESSION_EXPIRED") || code == Some("TOKEN_UNKNOWN") {
        return UploadError::Rejected("Sign in again to send your photos.".to_owned());
    }
    if code == Some("CREDENTIAL_BLOCKED") {
        return UploadError::Rejected(
            "This profile cannot send new contributions. Existing uploads can still be withdrawn from the status link."
                .to_owned(),
        );
    }
    if status == 400 {
        let reason = match code {
            Some("SCHEMA_INVALID") => Some(
                match response
                    .as_ref()
                    .and_then(|value| value.get("reason")?.as_str())
                {
                    Some("SPATIAL_NOT_TOLERATED") => BatchRejection::SpatialNotTolerated,
                    Some("NO_FIRMWARE_EPOCH") => BatchRejection::NoFirmwareEpoch,
                    Some("UNKNOWN_SIMULATION") => BatchRejection::UnknownSimulation,
                    Some("UNKNOWN_CONTROL") => BatchRejection::UnknownControl,
                    Some("SETTING_OUT_OF_RANGE") => BatchRejection::SettingOutOfRange,
                    Some("MISSING_SETTING") => BatchRejection::MissingSetting,
                    Some("SETTING_WITHOUT_MAPPING") => BatchRejection::SettingWithoutMapping,
                    Some("CHANGED_PHYSICAL_VALUE") => BatchRejection::ChangedPhysicalValue,
                    Some("PRIORITY_OVERRIDE") => BatchRejection::PriorityOverride,
                    Some("RENDER_MAPPING_INVALID") => BatchRejection::RenderMappingInvalid,
                    _ => BatchRejection::SchemaInvalid,
                },
            ),
            Some("BODY_UNKNOWN") => Some(BatchRejection::BodyUnknown),
            Some("RENDER_CLASS_MISMATCH") => Some(BatchRejection::RenderClassMismatch),
            _ => None,
        };
        if let Some(reason) = reason {
            return UploadError::BatchRejected(reason);
        }
    }
    UploadError::Rejected(format!("upload: HTTP {status}"))
}

async fn upload_envelope_with_token(
    envelope: &[u8],
    token: &StatusToken,
) -> Result<UploadReply, UploadError> {
    let response = Request::post(&api_url("/api/upload"))
        .header("Authorization", &format!("Bearer {}", token.as_str()))
        .header("Content-Type", "application/octet-stream")
        .body(Some(JsValue::from(Uint8Array::from(envelope))))
        .map_err(|error| UploadError::Rejected(error.to_string()))?
        .send()
        .await
        .map_err(|error| UploadError::Rejected(error.to_string()))?;
    if !response.ok() {
        let status = response.status();
        let retry_after = response.headers().get("Retry-After");
        let body = response.text().await.unwrap_or_default();
        return Err(upload_error(status, &body, retry_after.as_deref()));
    }
    #[derive(Deserialize)]
    struct Wire {
        contribution_id: String,
    }
    let wire: Wire = response
        .json()
        .await
        .map_err(|error| UploadError::Rejected(error.to_string()))?;
    Ok(UploadReply {
        contribution_id: wire.contribution_id,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CredentialMethod {
    Create,
    Get,
}

impl CredentialMethod {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Get => "get",
        }
    }
}

async fn call_credentials(method: CredentialMethod, options: &JsValue) -> Result<JsValue, String> {
    let name = method.as_str();
    let window = web_sys::window().ok_or_else(|| "no window".to_owned())?;
    let navigator = window.navigator();
    let container = Reflect::get(&navigator, &JsValue::from_str("credentials"))
        .map_err(|error| format!("{error:?}"))?;
    let function = Reflect::get(&container, &JsValue::from_str(name))
        .map_err(|error| format!("{error:?}"))?
        .dyn_into::<Function>()
        .map_err(|_| format!("credentials.{name} is unavailable"))?;
    let promise = function
        .call1(&container, options)
        .map_err(|error| format!("credentials.{name}: {error:?}"))?
        .dyn_into::<Promise>()
        .map_err(|_| format!("credentials.{name} did not return a promise"))?;
    JsFuture::from(promise)
        .await
        .map_err(|error| format!("credentials.{name}: {error:?}"))
}

fn patch_creation_options(options: &JsValue) -> Result<(), String> {
    let public_key = Reflect::get(options, &JsValue::from_str("publicKey"))
        .map_err(|error| format!("{error:?}"))?;
    replace_challenge(&public_key)?;
    let user = Reflect::get(&public_key, &JsValue::from_str("user"))
        .map_err(|error| format!("{error:?}"))?;
    replace_string_with_bytes(&user, "id")?;
    patch_descriptors(&public_key, "excludeCredentials")?;
    Ok(())
}

fn replace_challenge(public_key: &JsValue) -> Result<(), String> {
    replace_string_with_bytes(public_key, "challenge")
}

fn patch_descriptors(public_key: &JsValue, key: &str) -> Result<(), String> {
    let Ok(value) = Reflect::get(public_key, &JsValue::from_str(key)) else {
        return Ok(());
    };
    if !value.is_array() {
        return Ok(());
    }
    let descriptors = value
        .dyn_into::<Array>()
        .map_err(|_| "descriptors".to_owned())?;
    for descriptor in descriptors.iter() {
        replace_string_with_bytes(&descriptor, "id")?;
    }
    Ok(())
}

fn replace_string_with_bytes(object: &JsValue, key: &str) -> Result<(), String> {
    let value =
        Reflect::get(object, &JsValue::from_str(key)).map_err(|error| format!("{error:?}"))?;
    let Some(text) = value.as_string() else {
        return Ok(());
    };
    let bytes = decode_base64url(&text).ok_or_else(|| format!("{key} is not base64url"))?;
    set(object, key, &Uint8Array::from(bytes.as_slice()))
}

fn set(object: &JsValue, key: &str, value: &JsValue) -> Result<(), String> {
    Reflect::set(object, &JsValue::from_str(key), value)
        .map(|_| ())
        .map_err(|error| format!("{error:?}"))
}

fn credential_to_json(credential: &JsValue) -> Result<Value, String> {
    if let Ok(function) = Reflect::get(credential, &JsValue::from_str("toJSON"))
        && let Ok(function) = function.dyn_into::<Function>()
    {
        let value = function
            .call0(credential)
            .map_err(|error| format!("toJSON: {error:?}"))?;
        let text = js_sys::JSON::stringify(&value)
            .map_err(|error| format!("{error:?}"))?
            .as_string()
            .ok_or_else(|| "credential JSON is not a string".to_owned())?;
        return serde_json::from_str(&text).map_err(|error| error.to_string());
    }
    let mut out = serde_json::Map::new();
    out.insert(
        "id".to_owned(),
        Value::String(string_field(credential, "id")?),
    );
    out.insert(
        "rawId".to_owned(),
        Value::String(encode_base64url(&bytes_field(credential, "rawId")?)),
    );
    out.insert(
        "type".to_owned(),
        Value::String(string_field(credential, "type")?),
    );
    let response = Reflect::get(credential, &JsValue::from_str("response"))
        .map_err(|error| format!("{error:?}"))?;
    let mut response_json = serde_json::Map::new();
    for key in [
        "clientDataJSON",
        "attestationObject",
        "authenticatorData",
        "signature",
    ] {
        if let Ok(bytes) = bytes_field(&response, key) {
            response_json.insert(key.to_owned(), Value::String(encode_base64url(&bytes)));
        }
    }
    out.insert("response".to_owned(), Value::Object(response_json));
    out.insert(
        "clientExtensionResults".to_owned(),
        Value::Object(serde_json::Map::new()),
    );
    Ok(Value::Object(out))
}

fn string_field(object: &JsValue, key: &str) -> Result<String, String> {
    Reflect::get(object, &JsValue::from_str(key))
        .map_err(|error| format!("{error:?}"))?
        .as_string()
        .ok_or_else(|| format!("{key} is not a string"))
}

fn bytes_field(object: &JsValue, key: &str) -> Result<Vec<u8>, String> {
    let value =
        Reflect::get(object, &JsValue::from_str(key)).map_err(|error| format!("{error:?}"))?;
    if value.is_undefined() || value.is_null() {
        return Err(format!("{key} is absent"));
    }
    Ok(js_bytes(&value))
}

fn js_bytes(value: &JsValue) -> Vec<u8> {
    if let Ok(array) = value.clone().dyn_into::<Uint8Array>() {
        return array.to_vec();
    }
    Uint8Array::new(value).to_vec()
}

fn assertion_from_json(json: &Value) -> Result<PasskeyAssertion, String> {
    let credential_id = field_bytes(json, "rawId")?;
    let response = json
        .get("response")
        .ok_or_else(|| "assertion has no response".to_owned())?;
    Ok(PasskeyAssertion {
        credential_id,
        authenticator_data: field_bytes(response, "authenticatorData")?,
        client_data_json: field_bytes(response, "clientDataJSON")?,
        signature: field_bytes(response, "signature")?,
    })
}

fn field_bytes(json: &Value, key: &str) -> Result<Vec<u8>, String> {
    decode_base64url(
        json.get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("missing {key}"))?,
    )
    .ok_or_else(|| format!("{key} is not base64url"))
}

pub fn encode_base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(ALPHABET[(b0 >> 2) as usize] as char);
        out.push(ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(b2 & 0x3f) as usize] as char);
        }
    }
    out
}

pub fn decode_base64url(text: &str) -> Option<Vec<u8>> {
    let mut values = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        values.push(match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            b'=' => break,
            _ => return None,
        });
    }
    let mut out = Vec::with_capacity(values.len() * 3 / 4);
    for chunk in values.chunks(4) {
        match chunk.len() {
            4 => {
                out.push((chunk[0] << 2) | (chunk[1] >> 4));
                out.push((chunk[1] << 4) | (chunk[2] >> 2));
                out.push((chunk[2] << 6) | chunk[3]);
            }
            3 => {
                out.push((chunk[0] << 2) | (chunk[1] >> 4));
                out.push((chunk[1] << 4) | (chunk[2] >> 2));
            }
            2 => {
                out.push((chunk[0] << 2) | (chunk[1] >> 4));
            }
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unsupported_envelope_asks_for_a_reload() {
        let error = upload_error(
            426,
            r#"{"error":"ENVELOPE_VERSION_UNSUPPORTED","action":"reload_and_prepare"}"#,
            None,
        );
        assert_eq!(error, UploadError::ReloadRequired);
        assert!(error.message().contains("Reload"));
    }

    #[test]
    fn stale_snapshot_asks_for_reload_and_prepare() {
        let error = upload_error(
            409,
            r#"{"error":"SNAPSHOT_TOO_OLD","action":"reload_and_prepare"}"#,
            None,
        );
        assert!(error.requires_reload());
        let error = upload_error(
            400,
            r#"{"error":"SCHEMA_INVALID","action":"reload_and_prepare"}"#,
            None,
        );
        assert!(error.requires_reload());
    }

    #[test]
    fn another_rejection_keeps_the_status() {
        let error = upload_error(400, r#"{"error":"MALFORMED_ENVELOPE"}"#, None);
        assert_eq!(error, UploadError::Rejected("upload: HTTP 400".to_owned()));
    }

    #[test]
    fn only_definitive_batch_validation_errors_can_be_skipped() {
        assert_eq!(
            upload_error(400, r#"{"error":"SCHEMA_INVALID"}"#, None).batch_rejection(),
            Some(BatchRejection::SchemaInvalid)
        );
        assert_eq!(
            upload_error(
                400,
                r#"{"error":"SCHEMA_INVALID","reason":"SPATIAL_NOT_TOLERATED"}"#,
                None,
            )
            .batch_rejection(),
            Some(BatchRejection::SpatialNotTolerated)
        );
        for (status, code) in [
            (500, "SCHEMA_INVALID"),
            (401, "SESSION_EXPIRED"),
            (400, "SNAPSHOT_UNKNOWN"),
            (400, "NONCE_EXPIRED"),
            (400, "SEND_MANIFEST_INVALID"),
            (429, "RATE_LIMITED"),
            (400, "POW_INVALID"),
            (400, "MALFORMED_ENVELOPE"),
        ] {
            assert!(
                upload_error(status, &format!(r#"{{"error":"{code}"}}"#), None)
                    .batch_rejection()
                    .is_none()
            );
        }
    }

    #[test]
    fn rate_limit_scope_and_advisory_wait_are_typed() {
        let global = upload_error(
            429,
            r#"{"error":"RATE_LIMITED","reason":"UPLOAD_GLOBAL_LIMIT"}"#,
            Some("2"),
        );
        let credential = upload_error(
            429,
            r#"{"error":"RATE_LIMITED","reason":"UPLOAD_CREDENTIAL_LIMIT"}"#,
            Some("7"),
        );
        assert_eq!(
            global.throttle(),
            Some(UploadThrottle {
                scope: UploadThrottleScope::Global,
                retry_after_seconds: 2
            })
        );
        assert_eq!(
            credential.throttle(),
            Some(UploadThrottle {
                scope: UploadThrottleScope::Credential,
                retry_after_seconds: 7
            })
        );
        assert!(credential.batch_rejection().is_none());
        for header in [None, Some("0"), Some("invalid")] {
            assert_eq!(
                upload_error(429, "proxy rate limit", header).throttle(),
                Some(UploadThrottle {
                    scope: UploadThrottleScope::Unknown,
                    retry_after_seconds: 5
                })
            );
        }
        assert_eq!(
            upload_error(429, "", Some("9"))
                .throttle()
                .unwrap()
                .retry_after_seconds,
            9
        );
        assert!(
            upload_error(503, r#"{"error":"RATE_LIMITED"}"#, None)
                .throttle()
                .is_none()
        );
    }

    #[test]
    fn exhausted_attempt_budget_is_not_a_timed_throttle() {
        let error = upload_error(409, r#"{"error":"BATCH_ATTEMPTS_EXHAUSTED"}"#, Some("5"));
        assert_eq!(
            error.batch_rejection(),
            Some(BatchRejection::BatchAttemptsExhausted)
        );
        assert!(error.throttle().is_none());
        assert!(
            upload_error(500, r#"{"error":"BATCH_ATTEMPTS_EXHAUSTED"}"#, None)
                .batch_rejection()
                .is_none()
        );
    }
}
