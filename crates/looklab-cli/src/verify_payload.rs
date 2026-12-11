// SPDX-License-Identifier: AGPL-3.0-or-later
//! `looklab verify-payload`: reproduce a browser upload from a HAR under
//! wasmtime and compare it byte for byte.
//!
//! The flow is [docs/06 §5](../../../docs/06-privacy-and-payload.md) steps 1-4.
//! Nothing the site served beyond the HAR itself is consulted, and no keys.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use clap::{Args, ValueEnum};
use looklab_meta::{DrPriorityEvidence, ParsedMetadata, RawSerial};
use looklab_prep::{LocalImageKey, PrepParams, RawFormat, SeedFile};
use looklab_prep_module::{
    AlignmentSummary, BeginPrepareRequest, BuildManifestRequest, BuildManifestResponse,
    FinishPrepareRequest, Function, ManifestImageInput, ModuleError, ObserveJpegRequest,
    PrepareRequest, PrepareResponse, PreparedImageView, PriorTransformSpec, Response,
    SampleJpegRequest, VersionResponse,
};
use looklab_schema::{
    BodyId as SchemaBodyId, CapabilityKey, ConfirmationScope as SchemaConfirmationScope,
    Finding as SchemaFinding, LookId, MAX_CONFIRMATION_BYTES, MakernoteValues, ManualCatalog,
    ManualUrl, MappingError, ModeratorEvidence, ModeratorEvidenceKind, ModeratorFirmwareScope,
    MonoFilter, RenderClass as SchemaRenderClass, SettingSource, Sha256Hex, SimKey,
    applicable_controls, classify_card_render, classify_render, merge_manual_catalogs,
    settings_from_makernote_for, sim_from_makernote, validate_manual_catalog,
};
use looklab_server::StatusToken;
use looklab_server::body_schema::{
    Bodies, BodyRecord, validate_priority_settings, validate_settings,
};
use looklab_upload::{
    BatchManifest, BlobKind, BodyId, CardDeclaration, Challenge, CommunitySnapshotVersion,
    ContributionKind, ControlEntry, ControlKey, ControlSettings, DEFAULT_MAX_ATTESTATIONS,
    DEFAULT_MAX_BATCHES, Envelope, EnvelopeParts, EnvelopeV4, ExpectedAssertion, FirmwareId,
    FirmwareVersion, FirmwareVersionString, Intent, Limits, LookSlug, ManifestHash, ManifestImage,
    ManifestMetadata, ManualModeration, ManualWithdrawalRequest, MonochromeAuthorization, Nonce,
    PendingMode, PowParams, RawSerial as UploadSerial, RenderClass, RequestDomain, SendManifest,
    SendState, SendStatus, SessionPublicKey, SessionSignature, SignatureAlgorithm, StepIndex,
    StructuralVerdict, TopOriginReview, VERSION, VERSION_V4, VERSION_V6, WebAuthnAssertion,
    canonical_manifest_bytes, canonical_send_manifest_bytes, check_structure,
    encode_envelope_versioned, parse_envelope_strict, parse_envelope_v4, request_digest,
    send_manifest_hash, verify as verify_pow,
};
use p256::ecdsa::{Signature, VerifyingKey, signature::Verifier};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wasmtime::{Engine, Instance, Module, Store};

const STATE_FORMAT: &str = "looklab-verify-state/1";
const UPLOAD_PATH: &str = "/api/upload";
const MANUAL_CONFIRMATION_PATH: &str = "/api/manual-confirmations";
const MANUAL_WITHDRAWAL_PATH: &str = "/api/manual-confirmations/withdraw";
const MANUAL_SUMMARY_PREFIX: &str = "/api/manual-confirmations/";
const NONCE_PATH: &str = "/api/nonce";
const SESSION_PATH: &str = "/api/session";
const SESSION_STATUS_PATH: &str = "/api/session/status";
const SESSION_REVOKE_PATH: &str = "/api/session/revoke";
const WITHDRAW_PATH: &str = "/api/withdraw";
const MOD_QUEUE_PATH: &str = "/api/mod/queue";
const MOD_DECISION_PATH: &str = "/api/mod/decision";
const MOD_BLOCK_PATH: &str = "/api/mod/credential/block";
const MOD_CREDENTIAL_EVIDENCE_PATH: &str = "/api/mod/credential/evidence";
const MOD_CREDENTIAL_REVIEW_PREFIX: &str = "/api/mod/credential/evidence/";
const MOD_MESSAGE_PATH: &str = "/api/mod/proposal-message";
const MOD_PROPOSAL_PREFIX: &str = "/api/mod/proposal/";
const MOD_LOOK_PREFIX: &str = "/api/mod/look/";
const REGISTER_START_PATH: &str = "/api/passkey/register/start";
const REGISTER_FINISH_PATH: &str = "/api/passkey/register/finish";
const FILM_MODE_TAG: &str = "FilmMode";
const SESSION_TOKEN_WARNING: &str = "WARNING: this HAR carries a live session token with that credential's action rights; revoke it with DELETE /api/session, or Sign out, before sharing.";

/// The residual channels [docs/06 §5](../../../docs/06-privacy-and-payload.md)
/// documents as not closed.
const RESIDUAL_CHANNELS: &[&str] = &[
    "Residual channels (documented, not closed):",
    "- a client can choose which valid proof-of-work solutions it sends, leaking a few bits per batch at exponentially more work;",
    "- the session token: one server-chosen 32-byte value per browser that must match a recorded issue or the pinned hash;",
    "- the session public key: 65 client-chosen bytes per sign-in;",
    "- one randomized 64-byte ECDSA signature per action;",
    "- the credential ID chosen at passkey registration: a forged-key site picks it once (≤ 255 bytes, a one-time leak; it is then pinned across runs);",
    "- timing.",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DeclaredKind {
    Library,
    Rerender,
    Pattern,
    Gradient,
    Chart,
}

impl From<DeclaredKind> for ContributionKind {
    fn from(value: DeclaredKind) -> Self {
        match value {
            DeclaredKind::Library => Self::Library,
            DeclaredKind::Rerender => Self::Rerender,
            DeclaredKind::Pattern => Self::Pattern,
            DeclaredKind::Gradient => Self::Gradient,
            DeclaredKind::Chart => Self::Chart,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DeclaredIntent {
    Native,
    Recipe,
    Card,
}

/// The explicit contribution authorization the upload's monochrome batches carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DeclaredAuthorization {
    #[value(name = "model-development-180-days")]
    ModelDevelopment180Days,
}

impl From<DeclaredAuthorization> for MonochromeAuthorization {
    fn from(value: DeclaredAuthorization) -> Self {
        match value {
            DeclaredAuthorization::ModelDevelopment180Days => Self::ModelDevelopment180Days,
        }
    }
}

#[derive(Debug, Args)]
pub struct VerifyPayloadArgs {
    /// The local seed file exported by the client. SENSITIVE: it reveals sampling order.
    #[arg(long, value_name = "FILE")]
    pub seeds: Option<PathBuf>,
    /// HAR files exported from the browser request log; repeat for several sessions.
    #[arg(long = "har", value_name = "FILE", required = true)]
    pub har: Vec<PathBuf>,
    /// The source-built `looklab-prep-module` wasm binary.
    #[arg(long, value_name = "FILE")]
    pub module: PathBuf,
    /// The site's origin, for example `https://looklab.example`.
    #[arg(long, value_name = "URL")]
    pub origin: String,
    /// The site's WebAuthn relying-party ID, the registrable domain.
    #[arg(long = "rp-id", value_name = "DOMAIN")]
    pub rp_id: String,
    /// The source-built `data/` snapshot used to resolve bodies and controls.
    #[arg(long, value_name = "DIR", default_value = "data")]
    pub data: PathBuf,
    /// The contribution kind you declared to the site.
    #[arg(long, value_enum, value_name = "KIND")]
    pub kind: DeclaredKind,
    /// The fit intent you declared to the site.
    #[arg(long, value_enum, value_name = "INTENT")]
    pub intent: DeclaredIntent,
    /// The recipe's target look, required with `--intent recipe`.
    #[arg(long = "target-look", value_name = "SLUG")]
    pub target_look: Option<String>,
    /// The card firmware, as `<firmware-id>/<firmware-version>`, for `--intent card`
    /// when no image carries a render tag.
    #[arg(long, value_name = "ID/VERSION")]
    pub firmware: Option<String>,
    /// A control value you entered by hand, as `key=step`. Repeat for each.
    #[arg(long = "declare-setting", value_name = "KEY=STEP")]
    pub declare_setting: Vec<String>,
    /// The contributor's explicit monochrome model-development authorization; required for monochrome batches.
    #[arg(
        long = "monochrome-authorization",
        value_enum,
        value_name = "AUTHORIZATION"
    )]
    pub monochrome_authorization: Option<DeclaredAuthorization>,
    /// Where the credential id is recorded between runs. Defaults to
    /// `$XDG_STATE_HOME/looklab/verify.json`, else `~/.local/state/looklab/verify.json`.
    #[arg(long, value_name = "FILE")]
    pub state: Option<PathBuf>,
    /// Proof-of-work memory in KiB. Defaults to the server default, 16 MiB.
    #[arg(long = "pow-memory-kib", value_name = "KIB")]
    pub pow_memory_kib: Option<u32>,
    /// Proof-of-work iterations. Defaults to the server default, 1.
    #[arg(long = "pow-iterations", value_name = "N")]
    pub pow_iterations: Option<u32>,
    /// Proof-of-work difficulty in bits per image. Defaults to the server default, 8.
    #[arg(long = "pow-difficulty", value_name = "BITS")]
    pub pow_difficulty: Option<f64>,
    /// The RAW and JPEG files that went into the upload, each RAW before its JPEGs.
    #[arg(value_name = "FILES")]
    pub files: Vec<PathBuf>,
}

/// All audited payloads verified, but at least one item was definitively not received.
#[derive(Debug, thiserror::Error)]
#[error("payload verified but delivery is partial")]
pub struct VerifiedPartialDelivery;

pub fn run(args: &VerifyPayloadArgs) -> Result<()> {
    let findings = verify(args)?;
    print_report(&findings);
    if findings.status() == Status::Fail {
        bail!("payload verification failed");
    }
    if findings.partial_delivery.is_some() {
        if findings.status() != Status::Pass {
            bail!("partial delivery cannot be certified until payload review is resolved");
        }
        return Err(VerifiedPartialDelivery.into());
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Pass,
    Review,
    Fail,
}

#[derive(Debug, Default)]
struct Findings {
    lines: Vec<String>,
    review: Vec<String>,
    failures: Vec<String>,
    session_token: bool,
    partial_delivery: Option<PartialDelivery>,
}

#[derive(Debug)]
struct PartialDelivery {
    received: usize,
    rejected: usize,
}

impl Findings {
    fn note(&mut self, line: impl Into<String>) {
        self.lines.push(line.into());
    }

    fn fail(&mut self, reason: impl Into<String>) {
        self.failures.push(reason.into());
    }

    fn review(&mut self, item: impl Into<String>) {
        self.review.push(item.into());
    }

    fn status(&self) -> Status {
        if !self.failures.is_empty() {
            Status::Fail
        } else if !self.review.is_empty() {
            Status::Review
        } else {
            Status::Pass
        }
    }
}

fn print_report(findings: &Findings) {
    for line in &findings.lines {
        println!("{line}");
    }
    match findings.status() {
        Status::Pass => {
            if let Some(delivery) = &findings.partial_delivery {
                println!("\nPayload: verified");
                println!(
                    "Delivery: partial — {} received, {} definitively rejected",
                    delivery.received, delivery.rejected
                );
            } else {
                println!("\nPASS");
            }
        }
        Status::Review => {
            println!("\nREVIEW NEEDED");
            for item in &findings.review {
                println!("  - {item}");
            }
        }
        Status::Fail => {
            println!("\nFAIL");
            for reason in &findings.failures {
                println!("  - {reason}");
            }
            if !findings.review.is_empty() {
                println!("\nREVIEW NEEDED");
                for item in &findings.review {
                    println!("  - {item}");
                }
            }
        }
    }
    println!();
    for line in RESIDUAL_CHANNELS {
        println!("{line}");
    }
    if findings.session_token {
        println!();
        println!("{SESSION_TOKEN_WARNING}");
    }
}

#[derive(Debug, Clone)]
struct SignIn {
    credential_id: Vec<u8>,
    assertion: WebAuthnAssertion,
    public_key: SessionPublicKey,
    challenge: Challenge,
    token: Option<String>,
}

#[derive(Debug, Default)]
struct RunSession {
    credential_id: Option<Vec<u8>>,
    public_key: Option<SessionPublicKey>,
    token: Option<String>,
}

impl RunSession {
    fn observe_sign_in(&mut self, sign_in: &SignIn, findings: &mut Findings) {
        self.observe_credential(&sign_in.credential_id, findings);
        self.public_key = Some(sign_in.public_key);
        self.token = sign_in.token.clone();
    }

    fn observe_v4_credential(&mut self, credential_id: &[u8], findings: &mut Findings) {
        self.observe_credential(credential_id, findings);
    }

    fn observe_credential(&mut self, credential_id: &[u8], findings: &mut Findings) {
        match &self.credential_id {
            None => self.credential_id = Some(credential_id.to_vec()),
            Some(existing) if existing.as_slice() == credential_id => {}
            Some(existing) => findings.fail(format!(
                "the recorded sign-ins and v4 assertions name different credential ids: {} and {}",
                hex(existing),
                hex(credential_id)
            )),
        }
    }
}

/// The token and header-signature expectations one HAR's requests are held to.
struct AuthExpectation {
    expected: Option<String>,
    pinned_hash: Option<String>,
    seen: Option<String>,
    pinned_reviewed: bool,
}

impl AuthExpectation {
    fn new(expected: Option<String>, pinned_hash: Option<String>) -> Self {
        Self {
            expected,
            pinned_hash,
            seen: None,
            pinned_reviewed: false,
        }
    }
}

struct SignInFields {
    nonce: Nonce,
    credential_id: Vec<u8>,
    authenticator_data: Vec<u8>,
    client_data_json: Vec<u8>,
    signature: Vec<u8>,
    public_key: SessionPublicKey,
}

fn decode_sign_in(raw: &[u8]) -> std::result::Result<SignInFields, String> {
    let value: serde_json::Value = serde_json::from_slice(raw)
        .map_err(|error| format!("the sign-in body is not JSON: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "the sign-in body is not a JSON object".to_owned())?;
    const FIELDS: &[&str] = &[
        "nonce",
        "credential_id",
        "authenticator_data",
        "client_data_json",
        "signature",
        "public_key",
        "pow",
    ];
    for key in object.keys() {
        if !FIELDS.contains(&key.as_str()) {
            return Err(format!(
                "the sign-in body carries an unaccounted key {key:?}"
            ));
        }
    }
    let field = |name: &str| -> std::result::Result<&str, String> {
        object
            .get(name)
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("the sign-in body has no {name}"))
    };
    let decode = |name: &str, max: usize| -> std::result::Result<Vec<u8>, String> {
        let bytes = decode_url_field(field(name)?)
            .map_err(|error| format!("the sign-in body's {name} is not base64url: {error}"))?;
        if bytes.is_empty() || bytes.len() > max {
            return Err(format!(
                "the sign-in body's {name} is {} bytes, outside 1..={max}",
                bytes.len()
            ));
        }
        Ok(bytes)
    };
    let nonce_bytes = decode_url_field(field("nonce")?)
        .map_err(|error| format!("the sign-in body's nonce is not base64url: {error}"))?;
    let nonce = Nonce::from_slice(&nonce_bytes)
        .ok_or_else(|| "the sign-in body's nonce is not 32 base64url bytes".to_owned())?;
    let public_key = SessionPublicKey::from_base64url(field("public_key")?)
        .ok_or_else(|| "the sign-in body's public_key is not a 65-byte SEC1 point".to_owned())?;
    if let Some(pow) = object.get("pow")
        && !pow.as_array().is_some_and(|values| {
            values.len() == looklab_upload::POW_K && values.iter().all(serde_json::Value::is_u64)
        })
    {
        return Err(format!(
            "the sign-in body's pow is not {POW_K} unsigned integers",
            POW_K = looklab_upload::POW_K
        ));
    }
    Ok(SignInFields {
        nonce,
        credential_id: decode("credential_id", 255)?,
        authenticator_data: decode("authenticator_data", 512)?,
        client_data_json: decode("client_data_json", 1024)?,
        signature: decode("signature", 512)?,
        public_key,
    })
}

fn sign_in_from_fields(fields: SignInFields) -> SignIn {
    let digest = request_digest(RequestDomain::Session, &[]);
    let challenge = Challenge::for_sign_in(&fields.nonce, &digest, fields.public_key.as_bytes());
    SignIn {
        credential_id: fields.credential_id.clone(),
        assertion: WebAuthnAssertion {
            credential_id: fields.credential_id,
            authenticator_data: fields.authenticator_data,
            client_data_json: fields.client_data_json,
            signature: fields.signature,
        },
        public_key: fields.public_key,
        challenge,
        token: None,
    }
}

fn parse_sign_in(request: &HarRequest) -> Option<SignIn> {
    let body = request.body().ok()?;
    decode_sign_in(&body).ok().map(sign_in_from_fields)
}

#[derive(Deserialize)]
struct SessionResponse {
    status_token: String,
}

fn response_body(response: &HarResponse) -> Option<Vec<u8>> {
    let text = response.content.text.as_ref()?;
    match response.content.encoding.as_deref() {
        Some("base64") => decode_base64(text).ok(),
        Some(_) => None,
        None => Some(text.as_bytes().to_vec()),
    }
}

fn session_response_token(entry: &HarEntry) -> Option<String> {
    let body = response_body(entry.response.as_ref()?)?;
    serde_json::from_slice::<SessionResponse>(&body)
        .ok()
        .map(|response| response.status_token)
}

fn audit_session_response(entry: &HarEntry, findings: &mut Findings) {
    let Some(response) = entry.response.as_ref() else {
        findings.fail("the recorded sign-in has no response carrying a status_token");
        return;
    };
    let Some(body) = response_body(response) else {
        findings.fail("the recorded sign-in response body could not be read");
        return;
    };
    let Ok(parsed) = serde_json::from_slice::<SessionResponse>(&body) else {
        findings.fail("the recorded sign-in response is not a JSON object with a status_token");
        return;
    };
    if StatusToken::from_base64url(&parsed.status_token).is_none() {
        findings.fail("the recorded sign-in response's status_token is not 32 base64url bytes");
        return;
    }
    findings.note("  session: a 32-byte token was issued by the recorded sign-in");
    findings.session_token = true;
}

fn verify(args: &VerifyPayloadArgs) -> Result<Findings> {
    let origin = Origin::parse(&args.origin)
        .with_context(|| format!("--origin {:?} is not an origin", args.origin))?;
    if args.rp_id.trim().is_empty() {
        bail!("--rp-id must not be empty");
    }
    let intent = intent_before_files(args)?;
    let bodies = Bodies::load(&args.data.join("bodies"), &args.data.join("community"))
        .with_context(|| format!("loading bodies from {}", args.data.display()))?;
    if bodies.is_empty() {
        bail!(
            "{} has no body entities",
            args.data.join("bodies").display()
        );
    }
    let declarations = parse_declared_settings(&args.declare_setting)?;
    let hars: Vec<(PathBuf, Har)> = args
        .har
        .iter()
        .map(|path| Ok((path.clone(), Har::load(path)?)))
        .collect::<Result<_>>()?;

    let has_uploads = hars.iter().any(|(_, har)| {
        har.log
            .entries
            .iter()
            .any(|entry| classify(&entry.request, &origin) == RequestClass::Upload)
    });
    let has_manual_requests = hars.iter().any(|(_, har)| {
        har.log.entries.iter().any(|entry| {
            matches!(
                classify(&entry.request, &origin),
                RequestClass::ManualWithdrawal
                    | RequestClass::ManualConfirmation
                    | RequestClass::ManualModeration
                    | RequestClass::ManualSummary
            )
        })
    });
    let manuals = if has_manual_requests || (has_uploads && args.data.join("manuals").is_dir()) {
        Some(load_manual_catalog(&args.data)?)
    } else {
        None
    };

    let seeds = match args.seeds.as_deref() {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            Some(
                SeedFile::from_json(&text)
                    .with_context(|| format!("parsing {}", path.display()))?,
            )
        }
        None if has_uploads => bail!("--seeds is required when the HAR contains an upload"),
        None => None,
    };
    let module = ModuleHost::open(&args.module)?;
    let groups = if has_uploads {
        if args.files.is_empty() {
            bail!("RAW and JPEG files are required when the HAR contains an upload");
        }
        load_groups(&args.files)?
    } else {
        if !args.files.is_empty() {
            bail!("RAW and JPEG files were supplied but the HAR contains no upload to cover");
        }
        Vec::new()
    };
    let state_path = state_path(args.state.as_deref())?;
    let mut state = VerifyState::load(&state_path)?;

    let mut findings = Findings::default();
    findings.note("looklab verify-payload");
    findings.note(format!("origin: {origin}"));
    findings.note(format!("rp id: {}", args.rp_id));
    let version = &module.version;
    findings.note(format!(
        "module: {} (prep version {}, build id {})",
        args.module.display(),
        version.prep_version,
        hex(&version.build_id)
    ));
    findings.note(match (&args.seeds, &seeds) {
        (Some(path), Some(seeds)) => format!(
            "seeds: {} (prior-transform version {})",
            path.display(),
            seeds.prior_transform_version().get()
        ),
        _ => "seeds: none".to_owned(),
    });
    findings.note(format!("state: {}", state_path.display()));
    findings.note(format!(
        "files: {} in {} group(s)",
        args.files.len(),
        groups.len()
    ));

    let serials: Vec<(&str, &RawSerial)> = groups
        .iter()
        .flat_map(Group::files)
        .filter_map(|file| file.serial().map(|serial| (file.name.as_str(), serial)))
        .collect();

    let snapshot = manifest_snapshot_version(&hars, &origin, &mut findings);
    let reproduced = match &seeds {
        Some(seeds) if has_uploads => reproduce(&groups, seeds, &module, &mut findings),
        _ => Vec::new(),
    };
    let card_firmware = args
        .firmware
        .as_deref()
        .map(parse_card_firmware)
        .transpose()?;

    let service = Service {
        origin: &origin,
        rp_id: &args.rp_id,
        module: &module,
        reproduced: &reproduced,
        serials: &serials,
        pow: pow_params(args),
        bodies: &bodies,
        snapshot,
        kind: args.kind.into(),
        intent,
        card_firmware,
        declarations: &declarations,
        declaration_use: RefCell::new(BTreeSet::new()),
        monochrome_authorization: args.monochrome_authorization.map(Into::into),
        manuals: manuals.as_ref(),
    };

    let pinned = state
        .as_ref()
        .and_then(|state| state.record(&origin, &args.rp_id))
        .cloned();
    let mut run_session = RunSession::default();
    let mut covered = vec![0usize; reproduced.len()];
    let mut parsed: Vec<ParsedUpload> = Vec::new();
    let mut parsed_confirmations: Vec<ParsedConfirmation> = Vec::new();
    let mut receipts = Vec::new();
    let mut certified_sessions = BTreeMap::new();
    let mut order = 0;
    for (path, har) in &hars {
        findings.note("");
        findings.note(format!(
            "har: {} ({} requests)",
            path.display(),
            har.log.entries.len()
        ));
        let mut key = run_session
            .public_key
            .or_else(|| pinned.as_ref().and_then(CredentialRecord::session_key));
        let mut auth = AuthExpectation::new(
            run_session.token.clone(),
            pinned
                .as_ref()
                .and_then(|record| record.session_token_sha256.clone()),
        );
        let mut uploads = 0usize;
        let mut confirmations = 0usize;
        let mut withdrawals = 0usize;
        for entry in &har.log.entries {
            order += 1;
            let class = classify(&entry.request, &origin);
            let marker = match class {
                RequestClass::Unexpected => "[UNEXPECTED]",
                _ => "[expected]",
            };
            findings.note(format!(
                "  {marker} {} {}",
                entry.request.method, entry.request.url
            ));
            if class == RequestClass::Session
                && let Some(mut sign_in) = parse_sign_in(&entry.request)
            {
                sign_in.token = session_response_token(entry);
                if let Some(token) = &sign_in.token
                    && let Some(previous) =
                        certified_sessions.insert(token.clone(), sign_in.public_key)
                    && previous != sign_in.public_key
                {
                    findings.fail("one recorded session token certifies different public keys");
                }
                run_session.observe_sign_in(&sign_in, &mut findings);
                key = Some(sign_in.public_key);
                auth = AuthExpectation::new(sign_in.token, None);
            }
            let token = entry
                .request
                .headers
                .iter()
                .find(|header| header.name.eq_ignore_ascii_case("authorization"))
                .and_then(|header| header.value.strip_prefix("Bearer "));
            let known_session = token
                .and_then(|token| certified_sessions.get(token))
                .copied();
            let request_key = known_session.or(key);
            let mut known_auth = AuthExpectation::new(token.map(str::to_owned), None);
            let request_auth = if known_session.is_some() {
                &mut known_auth
            } else {
                &mut auth
            };
            match class {
                RequestClass::Unexpected => findings.fail(format!(
                    "unexpected request in {}: {} {}",
                    path.display(),
                    entry.request.method,
                    entry.request.url
                )),
                RequestClass::Upload => {
                    uploads += 1;
                    findings.note(format!("upload {} of {}", uploads, file_name(path)));
                    if let Some(upload) = parse_upload(entry, request_key, order, &mut findings) {
                        if let Some(credential_id) = &upload.credential_id {
                            run_session.observe_v4_credential(credential_id, &mut findings);
                        }
                        parsed.push(upload);
                    }
                }
                RequestClass::ManualConfirmation => {
                    confirmations += 1;
                    if let Some(confirmation) =
                        parse_confirmation(entry, request_key, order, &mut findings)
                    {
                        parsed_confirmations.push(confirmation);
                    }
                }
                RequestClass::ManualWithdrawal => withdrawals += 1,
                _ => {}
            }
            if UrlParts::parse(&entry.request.url).is_some_and(|parts| parts.origin() == origin.0) {
                audit_request(
                    &entry.request,
                    entry.started_date_time.as_deref(),
                    class,
                    &service,
                    request_auth,
                    request_key,
                    &mut findings,
                );
                if class == RequestClass::Session {
                    audit_session_response(entry, &mut findings);
                }
                if class == RequestClass::SendStatus
                    && let Some(receipt) = parse_send_status(entry, order, &mut findings)
                {
                    receipts.push(receipt);
                }
            }
        }
        if uploads == 0 && confirmations == 0 && withdrawals == 0 {
            findings.fail(format!(
                "{} has no POST {UPLOAD_PATH}, {MANUAL_CONFIRMATION_PATH} or {MANUAL_WITHDRAWAL_PATH} request",
                path.display()
            ));
        }
    }

    let mut sends: BTreeMap<[u8; 32], Vec<usize>> = BTreeMap::new();
    for (index, upload) in parsed.iter().enumerate() {
        sends
            .entry(*upload.envelope.nonce().as_bytes())
            .or_default()
            .push(index);
    }
    let resolved = reconcile_receipts(&parsed, &parsed_confirmations, &receipts, &mut findings);
    for (nonce, indices) in &sends {
        let label = format!("send {}", hex(&nonce[..4]));
        findings.note("");
        findings.note(format!("{label}: {} batch(es)", indices.len()));
        verify_send(
            &parsed,
            indices,
            resolved.get(nonce),
            &service,
            &label,
            &mut findings,
            &mut covered,
        );
    }
    verify_confirmations(
        &parsed,
        &sends,
        &parsed_confirmations,
        &resolved,
        &mut findings,
    );

    if service.monochrome_authorization.is_some()
        && !parsed
            .iter()
            .any(|upload| upload.envelope.manifest().render_class == RenderClass::Monochrome)
    {
        findings.fail(
            "--monochrome-authorization was declared, but no upload names a monochrome batch",
        );
    }
    for key in service.declarations.keys() {
        if !service.declaration_use.borrow().contains(key) {
            findings.fail(format!(
                "--declare-setting {key} is not applicable to any uploaded batch"
            ));
        }
    }

    if findings.failures.is_empty() && !parsed.is_empty() {
        for (index, count) in covered.iter().enumerate() {
            match count {
                1 => {}
                0 => findings.fail(format!(
                    "no upload names the reproduced image {index} (blob {}); the HAR does not cover every prepared image",
                    hex(&reproduced[index].blob_sha256)
                )),
                _ => findings.fail(format!(
                    "the reproduced image {index} (blob {}) appears in {count} uploads; each prepared image belongs to one batch",
                    hex(&reproduced[index].blob_sha256)
                )),
            }
        }
    }

    record_session(
        &mut state,
        &run_session,
        &state_path,
        &origin,
        &args.rp_id,
        &mut findings,
    )?;

    Ok(findings)
}

fn intent_before_files(args: &VerifyPayloadArgs) -> Result<Option<Intent>> {
    match args.intent {
        DeclaredIntent::Card => {
            if args.target_look.is_some() {
                bail!("--target-look is only meaningful with --intent recipe");
            }
            Ok(None)
        }
        DeclaredIntent::Native | DeclaredIntent::Recipe => {
            if args.firmware.is_some() {
                bail!("--firmware is only meaningful with --intent card");
            }
            Ok(Some(declared_intent(
                args.intent,
                args.target_look.as_deref(),
            )?))
        }
    }
}

fn load_manual_catalog(data: &Path) -> Result<ManualCatalog> {
    let root = data.join("manuals");
    if !root.is_dir() {
        bail!(
            "{} is not a directory; a manual confirmation withdrawal needs the local documented manual catalog",
            root.display()
        );
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&root).with_context(|| format!("reading {}", root.display()))? {
        let entry = entry.with_context(|| format!("reading {}", root.display()))?;
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("yaml") {
            continue;
        }
        let source = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        files.push((entry.file_name().to_string_lossy().into_owned(), source));
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    if files.is_empty() {
        bail!(
            "{} contains no manual catalog YAML; a manual confirmation withdrawal needs the local documented manual catalog",
            root.display()
        );
    }
    let catalogs = files
        .iter()
        .map(|(name, source)| {
            validate_manual_catalog(source).map_err(|errors| {
                anyhow!(
                    "{}/{name}: {}",
                    root.display(),
                    validation_error_text(&errors)
                )
            })
        })
        .collect::<Result<Vec<_>>>()?;
    merge_manual_catalogs(catalogs)
        .map_err(|errors| anyhow!("{}: {}", root.display(), validation_error_text(&errors)))
}

fn validation_error_text(errors: &[looklab_schema::ValidationError]) -> String {
    errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

fn parse_declared_settings(args: &[String]) -> Result<BTreeMap<ControlKey, StepIndex>> {
    let mut declarations = BTreeMap::new();
    for text in args {
        let (key, step) = text
            .split_once('=')
            .with_context(|| format!("--declare-setting {text:?} is not <key>=<step>"))?;
        let key = ControlKey::new(key.trim())
            .with_context(|| format!("--declare-setting {text:?}: invalid control key"))?;
        let step: i64 = step
            .trim()
            .parse()
            .with_context(|| format!("--declare-setting {text:?}: the step is not an integer"))?;
        if declarations
            .insert(key.clone(), StepIndex::new(step))
            .is_some()
        {
            bail!("--declare-setting names {key} twice");
        }
    }
    Ok(declarations)
}

/// The community snapshot the uploads name. One run may only name one.
fn manifest_snapshot_version(
    hars: &[(PathBuf, Har)],
    origin: &Origin,
    findings: &mut Findings,
) -> CommunitySnapshotVersion {
    let mut named = None;
    for (_, har) in hars {
        for entry in &har.log.entries {
            if classify(&entry.request, origin) != RequestClass::Upload {
                continue;
            }
            let Ok(body) = entry.request.body() else {
                continue;
            };
            let Ok(envelope) = parse_any_envelope(&body) else {
                continue;
            };
            let version = envelope.manifest().community_snapshot_version;
            match named {
                None => named = Some(version),
                Some(existing) if existing != version => findings.fail(format!(
                    "the uploads name different community snapshots ({existing} and {version})"
                )),
                Some(_) => {}
            }
        }
    }
    named.unwrap_or(CommunitySnapshotVersion::SHIPPED)
}

/// The declared fields one upload names: the kind, the declared intent, and
/// for intent `card` the declaration its images carry.
fn upload_declared(
    service: &Service<'_>,
    images: &[&ReproducedImage],
    findings: &mut Findings,
) -> Option<DeclaredFields> {
    let intent = match &service.intent {
        Some(intent) => intent.clone(),
        None => card_intent(images, service.card_firmware.as_ref(), findings)?,
    };
    Some(DeclaredFields {
        kind: service.kind,
        intent,
    })
}

fn card_intent(
    images: &[&ReproducedImage],
    declared: Option<&(FirmwareId, FirmwareVersion)>,
    findings: &mut Findings,
) -> Option<Intent> {
    let mut tags = images
        .iter()
        .filter_map(|image| image.metadata.render_tag.clone());
    let first = tags.next();
    if tags.any(|tag| Some(&tag) != first.as_ref()) {
        findings.fail("the upload's images disagree on the render tag; one batch carries one tag");
        return None;
    }
    match (first, declared) {
        (Some(tag), declared) => {
            if let Some((id, version)) = declared
                && (&tag.firmware_id != id || &tag.firmware_version != version)
            {
                findings.fail(format!(
                    "--firmware {id}/{version} disagrees with the render tag {}/{}",
                    tag.firmware_id, tag.firmware_version
                ));
            }
            Some(Intent::Card(CardDeclaration::Tagged(tag)))
        }
        (None, Some((id, version))) => Some(Intent::Card(CardDeclaration::user_declared(
            id.clone(),
            version.clone(),
        ))),
        (None, None) => {
            findings.fail(
                "the upload's intent is undetermined: --intent card needs --firmware <id>/<version> when no image carries a render tag",
            );
            None
        }
    }
}

fn parse_card_firmware(text: &str) -> Result<(FirmwareId, FirmwareVersion)> {
    let (id, version) = text
        .split_once('/')
        .with_context(|| format!("--firmware {text:?} is not <firmware-id>/<firmware-version>"))?;
    if version.contains('/') {
        bail!("--firmware {text:?} is not <firmware-id>/<firmware-version>");
    }
    let id = FirmwareId::new(id).map_err(|error| anyhow!("--firmware id {id:?}: {error}"))?;
    let version =
        FirmwareVersion::new(version).map_err(|error| anyhow!("--firmware version: {error}"))?;
    Ok((id, version))
}

fn declared_intent(intent: DeclaredIntent, target_look: Option<&str>) -> Result<Intent> {
    match intent {
        DeclaredIntent::Native => {
            if target_look.is_some() {
                bail!("--target-look is only meaningful with --intent recipe");
            }
            Ok(Intent::Native)
        }
        DeclaredIntent::Recipe => {
            let slug = target_look.context("--intent recipe needs --target-look")?;
            let target_look = LookSlug::new(slug)
                .with_context(|| format!("--target-look {slug:?} is not a look slug"))?;
            Ok(Intent::Recipe { target_look })
        }
        DeclaredIntent::Card => bail!("a card intent is resolved from the files"),
    }
}

#[derive(Debug, Clone, PartialEq)]
struct DeclaredFields {
    kind: ContributionKind,
    intent: Intent,
}

/// One control value in the batch settings.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BatchSetting {
    key: ControlKey,
    step: StepIndex,
    source: SettingSource,
    /// The makernote tag a reproduced value came from; empty when declared.
    tag: &'static str,
}

/// The batch fields the files determine, with each setting's source.
#[derive(Debug, Clone, PartialEq)]
struct BatchFields {
    version: CommunitySnapshotVersion,
    body: BodyId,
    firmware: FirmwareVersionString,
    render_class: RenderClass,
    simulation: Option<SimulationFields>,
    settings: ControlSettings,
    settings_sources: Vec<BatchSetting>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SimulationFields {
    sim: SimKey,
    family: LookId,
    mono_filter: Option<MonoFilter>,
}

struct DerivationInputs<'a> {
    version: CommunitySnapshotVersion,
    declarations: &'a BTreeMap<ControlKey, StepIndex>,
    manuals: Option<&'a ManualCatalog>,
    card: bool,
    card_family: Option<&'a LookId>,
    card_render_class: Option<RenderClass>,
    dr_priority: bool,
}

fn derive_batch(
    images: &[&ReproducedImage],
    bodies: &Bodies,
    inputs: &DerivationInputs<'_>,
    used: &RefCell<BTreeSet<ControlKey>>,
    findings: &mut Findings,
) -> Option<BatchFields> {
    let records = match bodies.at(inputs.version) {
        Ok(records) => records,
        Err(error) => {
            findings.fail(format!(
                "the manifest names community snapshot {}: {error}; --data has up to {}",
                inputs.version,
                bodies.current_version()
            ));
            return None;
        }
    };
    let first = images.first()?;
    let fields = match derive_one(&first.metadata, records, inputs, used) {
        Ok(fields) => fields,
        Err(reason) => {
            findings.fail(format!(
                "the files do not determine the batch fields: {reason}"
            ));
            return None;
        }
    };
    for image in &images[1..] {
        match derive_one(&image.metadata, records, inputs, used) {
            Ok(other) if other == fields => {}
            Ok(_) => {
                findings.fail(
                    "the images disagree on the batch fields; they must come from one body and one camera setting",
                );
                return None;
            }
            Err(reason) => {
                findings.fail(format!(
                    "the files do not determine the batch fields: {reason}"
                ));
                return None;
            }
        }
    }
    Some(fields)
}

fn derive_one(
    metadata: &ManifestMetadata,
    records: &BTreeMap<String, BodyRecord>,
    inputs: &DerivationInputs<'_>,
    used: &RefCell<BTreeSet<ControlKey>>,
) -> Result<BatchFields, String> {
    let version = inputs.version;
    let make = metadata
        .make
        .as_deref()
        .ok_or("the image carries no EXIF make")?;
    let model = metadata
        .model
        .as_deref()
        .ok_or("the image carries no EXIF model")?;
    let identified = match_body(records, make, model)?;
    let mut draft_record = None;
    let body = match identified {
        Some(body) => body,
        None => {
            if !looklab_meta::make_has_look_fields(Some(make)) {
                return Err(format!(
                    "no body in the data snapshot matches EXIF make {make:?} and model {model:?}; pass --data with the snapshot that contains it"
                ));
            }
            let body = looklab_schema::body_id_from_name(make, model)
                .map_err(|error| error.to_string())?;
            if let Some(camera) = inputs.manuals.and_then(|manuals| manuals.camera(&body)) {
                use looklab_server::body_draft::DraftError;
                match looklab_server::body_draft::derive(camera) {
                    Ok(draft) => {
                        let schema = looklab_schema::validate_control_schema(&draft.schema)
                            .map_err(|errors| validation_error_text(&errors))?;
                        draft_record = Some(BodyRecord {
                            make: camera.make.clone(),
                            model: camera.model.clone(),
                            exif_aliases: Vec::new(),
                            schema,
                        });
                    }
                    Err(DraftError::Missing(..)) => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
            body
        }
    };
    let available = records.get(body.as_str()).or(draft_record.as_ref());
    let record = match available.filter(|record| !record.schema.needs_mapping()) {
        Some(record) => record,
        None => {
            if !looklab_meta::make_has_look_fields(Some(make)) {
                return Err(format!("no makernote reader for {make}"));
            }
            let render_class = if metadata.makernote_reports_monochrome() {
                RenderClass::Monochrome
            } else {
                RenderClass::Colour
            };
            return Ok(BatchFields {
                version,
                body,
                firmware: FirmwareVersionString::new(metadata.firmware_for_unmapped())
                    .map_err(|error| error.to_string())?,
                render_class,
                simulation: None,
                settings: ControlSettings::new(Vec::new()).map_err(|error| error.to_string())?,
                settings_sources: Vec::new(),
            });
        }
    };
    let firmware_text = metadata
        .firmware
        .as_deref()
        .filter(|text| !text.is_empty())
        .ok_or("the image carries no EXIF firmware")?;
    let firmware = FirmwareVersionString::new(firmware_text)
        .map_err(|error| format!("EXIF firmware {firmware_text:?}: {error}"))?;
    let epoch = record
        .schema
        .resolve_firmware(firmware_text)
        .ok_or_else(|| format!("no epoch covers firmware {firmware_text}"))?
        .epoch;
    let values = MakernoteValues::from(metadata);
    let native = classify_render(epoch, &values);
    let native_sim = match &native {
        Ok(classification) => classification.native_sim.clone(),
        Err(_) => sim_from_makernote(epoch, &values)
            .map_err(|error| format!("the files do not determine the film simulation: {error}"))?,
    };
    let (render_class, family, mono_filter) =
        match (inputs.card, inputs.card_family, inputs.card_render_class) {
            (true, Some(family), Some(declared)) => {
                let declared = match declared {
                    RenderClass::Colour => SchemaRenderClass::Colour,
                    RenderClass::Monochrome => SchemaRenderClass::Monochrome,
                };
                let classified = classify_card_render(epoch, family, declared, &values)
                    .map_err(|error| format!("the card render does not classify: {error}"))?;
                (
                    schema_render_class(classified.render_class),
                    classified.family,
                    classified.mono_filter,
                )
            }
            _ => {
                let classification = native.map_err(|error| {
                    format!("the files do not determine the render class: {error}")
                })?;
                (
                    schema_render_class(classification.render_class),
                    classification.family,
                    classification.mono_filter,
                )
            }
        };
    if render_class == RenderClass::Monochrome && !epoch.supports_monochrome_intake(&family) {
        return Err(format!(
            "the schema does not accept monochrome intake for family {family}"
        ));
    }
    let reach = applicable_controls(epoch, &family);
    let (derived, problems) =
        settings_from_makernote_for(&record.schema, epoch.id, &family, &values);
    let mut sources: Vec<BatchSetting> = derived
        .entries()
        .iter()
        .map(|setting| BatchSetting {
            key: setting.key.clone(),
            step: StepIndex::new(setting.step),
            source: SettingSource::Reproduced,
            tag: setting.source.name(),
        })
        .filter(|setting| !inputs.dr_priority || !priority_overrides(&setting.key))
        .collect();
    for (key, step) in inputs.declarations {
        if inputs.dr_priority && priority_overrides(key) {
            continue;
        }
        let applicable = reach.mapped.contains(key)
            || reach.unmapped.contains(key)
            || reach.spatial.contains(key);
        if !applicable {
            continue;
        }
        if sources.iter().any(|setting| &setting.key == key) {
            continue;
        }
        used.borrow_mut().insert(key.clone());
        sources.push(BatchSetting {
            key: key.clone(),
            step: *step,
            source: SettingSource::Declared,
            tag: "",
        });
    }
    sources.sort_by(|left, right| left.key.cmp(&right.key));
    let deferred = render_class == RenderClass::Monochrome;
    let mut required: Vec<&ControlKey> = reach.mapped.iter().chain(&reach.unmapped).collect();
    if deferred {
        required.extend(reach.spatial.iter());
    }
    required.sort();
    required.dedup();
    if !inputs.card || deferred {
        for missing in required {
            if inputs.dr_priority && priority_overrides(missing) {
                continue;
            }
            if sources.iter().any(|setting| &setting.key == missing) {
                continue;
            }
            let detail = problems.iter().find_map(|problem| match problem {
                MappingError::MissingTag { control, .. }
                | MappingError::UnmappedValue { control, .. }
                | MappingError::ScaleNotNumeric { control, .. }
                | MappingError::NotOnStep { control, .. }
                    if control.as_str() == missing.as_str() =>
                {
                    Some(problem.to_string())
                }
                _ => None,
            });
            let reason = if reach.mapped.contains(missing) {
                "the makernote did not determine it"
            } else if reach.spatial.contains(missing) {
                "a deferred batch keeps its spatial settings"
            } else {
                "this snapshot maps no makernote tag for it"
            };
            let detail = detail
                .map(|detail| format!(" ({detail})"))
                .unwrap_or_default();
            return Err(format!(
                "control {missing} has no value: {reason}{detail}; declare it with --declare-setting {missing}=<step>",
            ));
        }
    }
    let entries: Vec<ControlEntry> = sources
        .iter()
        .map(|setting| ControlEntry::new(setting.key.clone(), setting.step, setting.source))
        .collect();
    let settings = ControlSettings::new(entries).map_err(|error| error.to_string())?;
    let validation_family = if inputs.card && inputs.card_family.is_none() {
        None
    } else {
        Some(family.clone())
    };
    let validate = if inputs.dr_priority {
        validate_priority_settings
    } else {
        validate_settings
    };
    validate(
        record,
        firmware_text,
        &native_sim,
        validation_family.as_ref(),
        &settings,
        inputs.card,
        deferred,
    )
    .map_err(|problem| format!("the derived settings are not valid for {body}: {problem}"))?;

    Ok(BatchFields {
        version,
        body,
        firmware,
        render_class,
        simulation: Some(SimulationFields {
            sim: native_sim,
            family,
            mono_filter,
        }),
        settings,
        settings_sources: sources,
    })
}

fn priority_overrides(key: &ControlKey) -> bool {
    matches!(
        key.as_str(),
        "dynamic_range" | "highlight_tone" | "shadow_tone"
    )
}

fn schema_render_class(render_class: SchemaRenderClass) -> RenderClass {
    match render_class {
        SchemaRenderClass::Colour => RenderClass::Colour,
        SchemaRenderClass::Monochrome => RenderClass::Monochrome,
    }
}

fn match_body(
    records: &BTreeMap<String, BodyRecord>,
    make: &str,
    model: &str,
) -> Result<Option<BodyId>, String> {
    let make = make.trim();
    let model = model.trim();
    let mut matches = Vec::new();
    for (id, record) in records {
        if record.make.eq_ignore_ascii_case(make)
            && (record.model.eq_ignore_ascii_case(model)
                || record
                    .exif_aliases
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(model)))
        {
            matches.push(id);
        }
    }
    match matches.as_slice() {
        [] => Ok(None),
        [id] => BodyId::new(id).map(Some).map_err(|error| error.to_string()),
        _ => Err(format!(
            "several bodies in the data snapshot match EXIF make {make:?} and model {model:?}: {matches:?}"
        )),
    }
}

fn print_batch_fields(
    derived: Option<&BatchFields>,
    declared: &DeclaredFields,
    bodies: &Bodies,
    findings: &mut Findings,
) {
    findings.note("");
    findings.note("batch fields");
    match derived {
        Some(fields) => {
            findings.note(format!(
                "  community snapshot: {} (named by the manifest; --data has up to {})",
                fields.version,
                bodies.current_version()
            ));
            findings.note(format!(
                "  body: {} (reproduced from EXIF make/model)",
                fields.body
            ));
            findings.note(format!(
                "  firmware: {} (reproduced from EXIF)",
                fields.firmware
            ));
            if let Some(simulation) = &fields.simulation {
                findings.note(format!(
                    "  sim: {} (reproduced from the {FILM_MODE_TAG} makernote)",
                    simulation.sim
                ));
                findings.note(format!(
                    "  render class: {:?} (reproduced from the schema and makernotes)",
                    fields.render_class
                ));
                findings.note(format!("  family: {} (schema family)", simulation.family));
                if let Some(filter) = simulation.mono_filter {
                    findings.note(format!("  mono filter: {filter:?} (reproduced)"));
                }
            } else {
                findings.note("  sim: unresolved (no camera settings mapping is available)");
            }
            let reproduced = fields
                .settings_sources
                .iter()
                .filter(|setting| setting.source == SettingSource::Reproduced)
                .count();
            let declared_count = fields.settings_sources.len() - reproduced;
            findings.note(format!(
                "  settings: {} controls ({reproduced} reproduced, {declared_count} declared)",
                fields.settings_sources.len()
            ));
            for setting in &fields.settings_sources {
                let origin = match setting.source {
                    SettingSource::Reproduced => format!("reproduced from {}", setting.tag),
                    SettingSource::Declared => "declared".to_owned(),
                };
                findings.note(format!(
                    "    {} = {} ({origin})",
                    setting.key,
                    setting.step.get()
                ));
            }
        }
        None => findings
            .note("  community snapshot, body, firmware, sim, settings: not reproduced (see FAIL)"),
    }
    findings.note(format!("  kind: {:?} (declared)", declared.kind));
    match &declared.intent {
        Intent::Native => findings.note("  intent: native (declared)"),
        Intent::Recipe { target_look } => findings.note(format!(
            "  intent: recipe (declared), target look: {target_look} (declared)"
        )),
        Intent::Card(declaration) => match declaration {
            CardDeclaration::Tagged(tag) => {
                findings.note("  intent: card (reproduced from the render tag)");
                findings.note(format!(
                    "  card firmware: {}/{} (reproduced from the render tag)",
                    tag.firmware_id, tag.firmware_version
                ));
                findings.note(format!(
                    "  card look: {}@{} (reproduced from the render tag)",
                    tag.look_slug, tag.look_version
                ));
                findings.note(format!(
                    "  card cid: {} (reproduced from the render tag)",
                    tag.cid_prefix_hex()
                ));
            }
            CardDeclaration::UserDeclared {
                firmware_id,
                firmware_version,
            } => {
                findings.note("  intent: card (declared)");
                findings.note(format!(
                    "  card firmware: {firmware_id}/{firmware_version} (declared)"
                ));
            }
        },
    }
}

fn expected_manifest(
    fields: &BatchFields,
    declared: &DeclaredFields,
    images: &[&ReproducedImage],
    authorization: Option<MonochromeAuthorization>,
) -> BatchManifest {
    BatchManifest {
        kind: declared.kind,
        intent: declared.intent.clone(),
        render_class: fields.render_class,
        monochrome_authorization: match fields.render_class {
            RenderClass::Colour => None,
            RenderClass::Monochrome => authorization,
        },
        body: fields.body.clone(),
        firmware_version: fields.firmware.clone(),
        sim_key: fields.simulation.as_ref().map_or_else(
            || {
                SimKey::new(looklab_upload::SimSelection::UNRESOLVED_WIRE)
                    .expect("reserved wire value")
            },
            |simulation| simulation.sim.clone(),
        ),
        community_snapshot_version: fields.version,
        settings: fields.settings.clone(),
        images: images
            .iter()
            .map(|image| ManifestImage {
                meta: image.metadata.clone(),
                rerender_group: image
                    .rerender_group
                    .map(looklab_upload::RerenderGroupId::new),
                blob_sha256: image.blob_sha256,
                blob_kind: BlobKind::Samples,
            })
            .collect(),
    }
}

struct Service<'a> {
    origin: &'a Origin,
    rp_id: &'a str,
    module: &'a ModuleHost,
    reproduced: &'a [ReproducedImage],
    serials: &'a [(&'a str, &'a UploadSerial)],
    pow: PowParams,
    bodies: &'a Bodies,
    snapshot: CommunitySnapshotVersion,
    kind: ContributionKind,
    /// The declared intent, absent when `--intent card` resolves it per upload.
    intent: Option<Intent>,
    card_firmware: Option<(FirmwareId, FirmwareVersion)>,
    declarations: &'a BTreeMap<ControlKey, StepIndex>,
    /// Declarations applicable to at least one uploaded batch.
    declaration_use: RefCell<BTreeSet<ControlKey>>,
    monochrome_authorization: Option<MonochromeAuthorization>,
    manuals: Option<&'a ManualCatalog>,
}

#[derive(Debug)]
struct ReproducedImage {
    metadata: ManifestMetadata,
    dr_priority: Option<DrPriorityEvidence>,
    rerender_group: Option<[u8; 16]>,
    blob: Vec<u8>,
    blob_sha256: [u8; 32],
}

enum UploadEnvelope {
    Session(Envelope),
    V4(EnvelopeV4),
}

impl UploadEnvelope {
    fn version(&self) -> u16 {
        match self {
            Self::Session(envelope) => envelope.version,
            Self::V4(_) => VERSION_V4,
        }
    }

    fn nonce(&self) -> Nonce {
        match self {
            Self::Session(envelope) => envelope.nonce,
            Self::V4(envelope) => envelope.nonce,
        }
    }

    fn send_manifest(&self) -> &SendManifest {
        match self {
            Self::Session(envelope) => &envelope.send_manifest,
            Self::V4(envelope) => &envelope.send_manifest,
        }
    }

    fn send_manifest_bytes(&self) -> &[u8] {
        match self {
            Self::Session(envelope) => &envelope.send_manifest_bytes,
            Self::V4(envelope) => &envelope.send_manifest_bytes,
        }
    }

    fn manifest(&self) -> &BatchManifest {
        match self {
            Self::Session(envelope) => &envelope.manifest,
            Self::V4(envelope) => &envelope.manifest,
        }
    }

    fn pending_mode(&self) -> Option<&PendingMode> {
        match self {
            Self::Session(envelope) => envelope.pending_mode.as_ref(),
            Self::V4(_) => None,
        }
    }

    fn manifest_bytes(&self) -> &[u8] {
        match self {
            Self::Session(envelope) => &envelope.manifest_bytes,
            Self::V4(envelope) => &envelope.manifest_bytes,
        }
    }

    fn manifest_hash(&self) -> ManifestHash {
        match self {
            Self::Session(envelope) => envelope.manifest_hash(),
            Self::V4(envelope) => envelope.manifest_hash(),
        }
    }

    fn challenge(&self) -> Challenge {
        match self {
            Self::Session(envelope) => envelope.challenge(),
            Self::V4(envelope) => envelope.challenge(),
        }
    }

    fn pow_challenge(&self) -> Challenge {
        match self {
            Self::Session(envelope) => envelope.pow_challenge(),
            Self::V4(envelope) => envelope.pow_challenge(),
        }
    }

    fn blobs(&self) -> &[Vec<u8>] {
        match self {
            Self::Session(envelope) => &envelope.blobs,
            Self::V4(envelope) => &envelope.blobs,
        }
    }

    fn session_signature(&self) -> Option<&SessionSignature> {
        match self {
            Self::Session(envelope) => Some(&envelope.session_signature),
            Self::V4(_) => None,
        }
    }
}

fn peek_version(body: &[u8]) -> Option<u16> {
    if body.len() >= 8 && body[..6] == looklab_upload::MAGIC {
        Some(u16::from_le_bytes([body[6], body[7]]))
    } else {
        None
    }
}

fn parse_any_envelope(
    body: &[u8],
) -> std::result::Result<UploadEnvelope, looklab_upload::EnvelopeError> {
    if peek_version(body) == Some(VERSION_V4) {
        parse_envelope_v4(body, &Limits::default()).map(UploadEnvelope::V4)
    } else {
        parse_envelope_strict(body, &Limits::default()).map(UploadEnvelope::Session)
    }
}

struct ParsedUpload {
    envelope: UploadEnvelope,
    body: Vec<u8>,
    /// The session key the recorded sign-in certified, when the HAR has one.
    session: Option<SessionPublicKey>,
    /// The passkey credential id a version-4 assertion names.
    credential_id: Option<Vec<u8>>,
    order: usize,
    response: Option<i32>,
    contribution_id: Option<String>,
    definitive_batch_rejection: bool,
}

/// Match the sender's definitive, batch-local validation errors. A bare 400
/// (or a response requiring re-preparation) is not a rejection of this item.
fn is_definitive_batch_rejection(status: Option<i32>, body: Option<&serde_json::Value>) -> bool {
    status == Some(400)
        && body.is_some_and(|body| {
            body.get("action").and_then(serde_json::Value::as_str) != Some("reload_and_prepare")
                && matches!(
                    body.get("error").and_then(serde_json::Value::as_str),
                    Some("SCHEMA_INVALID" | "BODY_UNKNOWN" | "RENDER_CLASS_MISMATCH")
                )
        })
}

#[cfg(test)]
#[test]
fn only_batch_local_http_400_can_be_definitive() {
    for error in ["SCHEMA_INVALID", "BODY_UNKNOWN", "RENDER_CLASS_MISMATCH"] {
        let body = serde_json::json!({ "error": error });
        assert!(is_definitive_batch_rejection(Some(400), Some(&body)));
        assert!(!is_definitive_batch_rejection(Some(500), Some(&body)));
        let body = serde_json::json!({ "error": error, "action": "reload_and_prepare" });
        assert!(!is_definitive_batch_rejection(Some(400), Some(&body)));
    }
    for error in [
        "POW_INVALID",
        "SNAPSHOT_UNKNOWN",
        "SNAPSHOT_TOO_OLD",
        "ENVELOPE_VERSION_UNSUPPORTED",
        "SESSION_EXPIRED",
        "SEND_EXPIRED",
        "SEND_REPLAYED",
        "MALFORMED_ENVELOPE",
    ] {
        let body = serde_json::json!({ "error": error });
        assert!(!is_definitive_batch_rejection(Some(400), Some(&body)));
    }
    assert!(!is_definitive_batch_rejection(Some(400), None));
}

fn parse_upload(
    entry: &HarEntry,
    session: Option<SessionPublicKey>,
    order: usize,
    findings: &mut Findings,
) -> Option<ParsedUpload> {
    let request = &entry.request;
    if let Some(mime_type) = request
        .post_data
        .as_ref()
        .and_then(|post| post.mime_type.as_deref())
        && !mime_type.starts_with("application/octet-stream")
    {
        findings.fail(format!(
            "the upload request's content type is {mime_type:?}, expected application/octet-stream"
        ));
    }
    let body = match request.body() {
        Ok(body) => body,
        Err(error) => {
            findings.fail(format!("the upload body could not be extracted: {error}"));
            return None;
        }
    };
    let envelope = match parse_any_envelope(&body) {
        Ok(envelope) => envelope,
        Err(error) => {
            findings.fail(format!(
                "the upload body is not the canonical envelope: {error}"
            ));
            return None;
        }
    };
    findings.note(format!(
        "  envelope: canonical LLUPLD version {}, {} bytes, no trailing bytes",
        envelope.version(),
        body.len()
    ));
    if envelope.version() == VERSION_V4 {
        findings
            .note("  recorded under the superseded passkey-per-send protocol (envelope version 4)");
    }
    findings.note(format!(
        "  nonce: {} bytes",
        envelope.nonce().as_bytes().len()
    ));
    findings.note(format!(
        "  send manifest: {} batch(es), {} attestation(s)",
        envelope.send_manifest().batches.len(),
        envelope.send_manifest().attestations.len()
    ));
    let credential_id = match &envelope {
        UploadEnvelope::V4(envelope) => Some(envelope.assertion.credential_id.clone()),
        UploadEnvelope::Session(_) => None,
    };
    let response = entry.response.as_ref().and_then(|response| response.status);
    let response_json = entry
        .response
        .as_ref()
        .and_then(response_body)
        .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body).ok());
    Some(ParsedUpload {
        envelope,
        body,
        session,
        credential_id,
        order,
        response,
        contribution_id: response_json
            .as_ref()
            .and_then(|body| body.get("contribution_id")?.as_str().map(str::to_owned)),
        definitive_batch_rejection: is_definitive_batch_rejection(response, response_json.as_ref()),
    })
}

struct CapturedSendStatus {
    nonce: [u8; 32],
    manifest: [u8; 32],
    order: usize,
    status: SendStatus,
}

fn parse_send_status(
    entry: &HarEntry,
    order: usize,
    findings: &mut Findings,
) -> Option<CapturedSendStatus> {
    let path = UrlParts::parse(&entry.request.url)?;
    let (nonce, manifest) = send_status_path(path.path())?;
    let response = entry.response.as_ref()?;
    if response.status != Some(200) {
        return None;
    }
    let body = response_body(response)?;
    let Ok(status) = serde_json::from_slice::<SendStatus>(&body) else {
        findings.fail("the send-status response does not carry a typed receipt snapshot");
        return None;
    };
    if !looklab_server::CredentialId::try_from(status.credential_id.as_str())
        .is_ok_and(|credential| credential.as_str() == status.credential_id)
        || (status.state != SendState::Open && status.expires_in_seconds != 0)
    {
        findings.fail("the send-status response has an invalid owner or lifetime");
        return None;
    }
    Some(CapturedSendStatus {
        nonce,
        manifest,
        order,
        status,
    })
}

/// The request indices that count towards image coverage. Every request still
/// undergoes the normal canonical payload, work and signature checks.
struct SendResolution {
    batches: BTreeSet<usize>,
}

struct ReceiptAttempt {
    hash: [u8; 32],
    order: usize,
    batch: Option<usize>,
    response: Option<i32>,
    contribution_id: Option<String>,
    definitive_batch_rejection: bool,
}

struct OutstandingReceipt {
    item: [u8; 32],
    nonce: [u8; 32],
    terminal_order: usize,
    /// A unique, captured, definitively rejected batch attempt, if any.
    rejected_batch: Option<usize>,
}

fn valid_contribution_id(id: Option<&str>) -> bool {
    id.is_some_and(|id| looklab_server::ContributionId::try_from(id).is_ok())
}

/// Re-signing or solving fresh work does not change the batch's serial field.
fn same_batch_serial(left: &ParsedUpload, right: &ParsedUpload) -> bool {
    let (UploadEnvelope::Session(left), UploadEnvelope::Session(right)) =
        (&left.envelope, &right.envelope)
    else {
        return false;
    };
    match (&left.serial, &right.serial) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            let mut left_field = Vec::new();
            let mut right_field = Vec::new();
            left.write_envelope_field(&mut left_field);
            right.write_envelope_field(&mut right_field);
            left_field == right_field
        }
        _ => false,
    }
}

/// Reconcile explicit receipts and response outcomes across the captured
/// attempts. A partial instance can be replaced only after its missing members
/// are proven unreceived by a terminal status, with a later received attempt.
fn reconcile_receipts(
    uploads: &[ParsedUpload],
    confirmations: &[ParsedConfirmation],
    statuses: &[CapturedSendStatus],
    findings: &mut Findings,
) -> BTreeMap<[u8; 32], SendResolution> {
    let mut manifests = BTreeMap::<[u8; 32], (&SendManifest, Vec<ReceiptAttempt>)>::new();
    for (index, upload) in uploads.iter().enumerate() {
        let envelope = &upload.envelope;
        if envelope.version() == VERSION_V4 {
            continue;
        }
        manifests
            .entry(*envelope.nonce().as_bytes())
            .or_insert_with(|| (envelope.send_manifest(), Vec::new()))
            .1
            .push(ReceiptAttempt {
                hash: *envelope.manifest_hash().as_bytes(),
                order: upload.order,
                batch: Some(index),
                response: upload.response,
                contribution_id: upload.contribution_id.clone(),
                definitive_batch_rejection: upload.definitive_batch_rejection,
            });
    }
    for confirmation in confirmations {
        manifests
            .entry(*confirmation.nonce.as_bytes())
            .or_insert_with(|| (&confirmation.send_manifest, Vec::new()))
            .1
            .push(ReceiptAttempt {
                hash: *confirmation.digest.as_bytes(),
                order: confirmation.order,
                batch: None,
                response: confirmation.response,
                contribution_id: None,
                definitive_batch_rejection: false,
            });
    }
    let mut resolutions = BTreeMap::new();
    let mut accepted = BTreeMap::<[u8; 32], Vec<(usize, bool)>>::new();
    let mut batch_payloads = BTreeMap::new();
    for upload in uploads
        .iter()
        .filter(|upload| upload.envelope.version() != VERSION_V4)
    {
        let hash = upload.envelope.manifest_hash();
        if let Some(previous) = batch_payloads.insert(hash, upload)
            && !same_batch_serial(previous, upload)
        {
            findings.fail("requests for one batch hash carry different serial fields");
        }
    }
    let mut outstanding = Vec::new();
    let mut missing_signed_attempt = false;
    let mut owner = None;
    for snapshot in statuses {
        if owner.is_some_and(|id| id != &snapshot.status.credential_id) {
            findings.fail("send-status responses name different credential owners");
        }
        owner = Some(&snapshot.status.credential_id);
        if !manifests.contains_key(&snapshot.nonce)
            && (!snapshot.status.batches.is_empty() || !snapshot.status.attestations.is_empty())
        {
            findings.fail("a send-status response names received or declared items without a captured send manifest");
        }
    }
    for (nonce, (manifest, attempts)) in manifests {
        let label = format!("send {}", hex(&nonce[..4]));
        if uploads.iter().any(|upload| {
            upload.envelope.nonce().as_bytes() == &nonce && upload.envelope.version() == VERSION_V4
        }) {
            // Historical sends cannot use session-protocol reconciliation evidence.
            continue;
        }
        let declared: BTreeSet<[u8; 32]> = manifest
            .batches
            .iter()
            .map(|hash| *hash.as_bytes())
            .chain(manifest.attestations.iter().map(|hash| *hash.as_bytes()))
            .collect();
        let found: BTreeSet<[u8; 32]> = attempts.iter().map(|attempt| attempt.hash).collect();
        missing_signed_attempt |= found != declared;
        findings.note(format!(
            "{label}: {} signed item(s), {} captured request attempt(s)",
            declared.len(),
            attempts.len()
        ));
        if !found.is_subset(&declared) {
            findings.fail(format!(
                "{label}: a request names an item outside the send manifest"
            ));
            continue;
        }
        let first = attempts.iter().map(|attempt| attempt.order).min().unwrap();
        let last = attempts.iter().map(|attempt| attempt.order).max().unwrap();
        let hash = send_manifest_hash(manifest);
        let mut snapshots: Vec<_> = statuses
            .iter()
            .filter(|snapshot| snapshot.nonce == nonce)
            .collect();
        snapshots.sort_by_key(|snapshot| snapshot.order);
        let mut received = BTreeMap::<[u8; 32], (usize, (String, i64))>::new();
        let mut terminal = None;
        let mut established = false;
        for snapshot in &snapshots {
            let status = &snapshot.status;
            if &snapshot.manifest != hash.as_bytes() {
                findings.fail(format!("{label}: the send-status manifest binding differs"));
                continue;
            }
            let empty = status.batches.is_empty() && status.attestations.is_empty();
            if !empty {
                if status
                    .batches
                    .iter()
                    .map(|item| item.hash)
                    .ne(manifest.batches.iter().copied())
                    || status
                        .attestations
                        .iter()
                        .map(|item| item.hash)
                        .ne(manifest.attestations.iter().copied())
                {
                    findings.fail(format!(
                        "{label}: the send-status inventory differs from the declared manifest"
                    ));
                    continue;
                }
                established = true;
            } else if established || status.state == SendState::Withdrawn {
                findings.fail(format!(
                    "{label}: an established send-status binding disappeared"
                ));
                continue;
            }
            let was_terminal = terminal.is_some();
            if terminal.is_some_and(|(_, state)| {
                status.state == SendState::Open
                    || (state == SendState::Withdrawn && status.state != SendState::Withdrawn)
            }) {
                findings.fail(format!(
                    "{label}: a terminal send-status subsequently reopened"
                ));
            }
            if status.state != SendState::Open {
                terminal = Some((snapshot.order, status.state));
            }
            let mut at_snapshot = BTreeMap::new();
            for item in &status.batches {
                if let Some(receipt) = &item.receipt {
                    if looklab_server::ContributionId::try_from(receipt.contribution_id.as_str())
                        .is_err()
                        || receipt.received_at < 0
                    {
                        findings.fail(format!("{label}: an invalid batch receipt"));
                    }
                    at_snapshot.insert(
                        *item.hash.as_bytes(),
                        (receipt.contribution_id.clone(), receipt.received_at),
                    );
                }
            }
            for item in &status.attestations {
                if let Some(receipt) = &item.receipt {
                    if receipt.confirmation_id <= 0 || receipt.received_at < 0 {
                        findings.fail(format!("{label}: an invalid attestation receipt"));
                    }
                    at_snapshot.insert(
                        *item.hash.as_bytes(),
                        (receipt.confirmation_id.to_string(), receipt.received_at),
                    );
                }
            }
            for (item, (_, id)) in &received {
                if at_snapshot.get(item) != Some(id) {
                    findings.fail(format!(
                        "{label}: a previously observed receipt changed or disappeared"
                    ));
                }
            }
            for (item, id) in at_snapshot {
                if was_terminal && !received.contains_key(&item) {
                    findings.fail(format!(
                        "{label}: a receipt appeared after terminal send status"
                    ));
                }
                if !attempts
                    .iter()
                    .any(|attempt| attempt.hash == item && attempt.order < snapshot.order)
                {
                    findings.fail(format!(
                        "{label}: a received item has no preceding captured request"
                    ));
                }
                received.entry(item).or_insert((snapshot.order, id));
            }
        }
        let needs_proof = attempts.len() != declared.len()
            || found != declared
            || attempts.iter().any(|attempt| {
                attempt
                    .response
                    .is_some_and(|code| code != if attempt.batch.is_some() { 201 } else { 200 })
            })
            || snapshots.iter().any(|snapshot| snapshot.order > first);
        if !needs_proof {
            for attempt in attempts {
                accepted.entry(attempt.hash).or_default().push((
                    attempt.order,
                    attempt.response == Some(if attempt.batch.is_some() { 201 } else { 200 })
                        && (attempt.batch.is_none()
                            || valid_contribution_id(attempt.contribution_id.as_deref())),
                ));
            }
            continue;
        }
        let mut resolution = SendResolution {
            batches: BTreeSet::new(),
        };
        let mut complete = true;
        for item in declared {
            let mut item_attempts = attempts.iter().filter(|attempt| attempt.hash == item);
            let successful: Vec<_> = item_attempts
                .clone()
                .filter(|attempt| {
                    attempt.response == Some(if attempt.batch.is_some() { 201 } else { 200 })
                })
                .collect();
            if successful.len() > 1 {
                findings.fail(format!("{label}: an item received more than once"));
                complete = false;
            }
            if let Some(success) = successful.first() {
                if success.batch.is_some()
                    && (!valid_contribution_id(success.contribution_id.as_deref())
                        || received.get(&item).is_some_and(|(_, (id, _))| {
                            Some(id) != success.contribution_id.as_ref()
                        }))
                {
                    findings.fail(format!("{label}: the HTTP receipt differs from the send-status receipt or has no contribution id"));
                    complete = false;
                }
                if snapshots.iter().any(|snapshot| {
                    snapshot.order > success.order
                        && !snapshot.status.batches.iter().any(|item_status| {
                            item_status.hash.as_bytes() == &item && item_status.receipt.is_some()
                        })
                        && !snapshot.status.attestations.iter().any(|item_status| {
                            item_status.hash.as_bytes() == &item && item_status.receipt.is_some()
                        })
                }) {
                    findings.fail(format!("{label}: a successful request is missing from a later authoritative receipt"));
                    complete = false;
                }
            }
            let receipt = received.get(&item);
            if let Some(attempt) = successful.first().copied().or_else(|| {
                receipt.and_then(|(order, _)| {
                    item_attempts.find(|attempt| {
                        attempt.order < *order
                            && attempt.response.is_none_or(|code| code <= 0 || code >= 500)
                    })
                })
            }) {
                accepted
                    .entry(item)
                    .or_default()
                    .push((attempt.order, true));
                if let Some(index) = attempt.batch {
                    resolution.batches.insert(index);
                }
            } else if receipt.is_some() {
                findings.fail(format!(
                    "{label}: a receipt has no captured request capable of committing"
                ));
                complete = false;
            } else if let Some((order, SendState::Terminal)) =
                terminal.filter(|(order, _)| *order > last)
            {
                let mut item_attempts = attempts.iter().filter(|attempt| attempt.hash == item);
                let rejected_batch = item_attempts.next().and_then(|attempt| {
                    (attempt.definitive_batch_rejection
                        && attempt.contribution_id.is_none()
                        && item_attempts.next().is_none())
                    .then_some(attempt.batch)
                    .flatten()
                });
                outstanding.push(OutstandingReceipt {
                    item,
                    nonce,
                    terminal_order: order,
                    rejected_batch,
                });
            } else {
                findings.fail(format!("{label}: item {} is missing from the HAR's authoritative receipts; the send is not fully verified (a batch may appear more than once)", hex(&item)));
                complete = false;
            }
        }
        if complete {
            resolutions.insert(nonce, resolution);
        }
    }
    let mut rejected = BTreeSet::new();
    for outstanding in outstanding {
        let item = outstanding.item;
        if accepted.get(&item).is_some_and(|orders| {
            orders.len() == 1 && orders[0].0 > outstanding.terminal_order && orders[0].1
        }) {
            // A uniquely received later attempt supersedes this earlier failure.
            continue;
        }
        if !accepted.contains_key(&item)
            && let Some(index) = outstanding.rejected_batch
            && let Some(resolution) = resolutions.get_mut(&outstanding.nonce)
            && rejected.insert(item)
        {
            // Count the reproduced rejection exactly once for payload coverage,
            // but separately from received items for delivery.
            resolution.batches.insert(index);
            findings.note(format!(
                "send {}: batch {} was definitively rejected and has no receipt in subsequent terminal status",
                hex(&outstanding.nonce[..4]),
                hex(&item)
            ));
        } else {
            findings.fail(format!("batch or attestation {} is missing from the HAR after terminal send status; no unique later receipt or definitive batch rejection", hex(&item)));
        }
    }
    if !rejected.is_empty() {
        if missing_signed_attempt
            || accepted
                .values()
                .any(|orders| orders.len() != 1 || !orders[0].1)
            || uploads
                .iter()
                .any(|upload| upload.envelope.version() == VERSION_V4)
        {
            findings.fail("partial delivery requires a unique explicit receipt or definitive rejection for every signed item");
        }
        findings.partial_delivery = Some(PartialDelivery {
            received: accepted.len(),
            rejected: rejected.len(),
        });
    }
    resolutions
}

fn verify_send(
    parsed: &[ParsedUpload],
    indices: &[usize],
    resolved: Option<&SendResolution>,
    service: &Service<'_>,
    label: &str,
    findings: &mut Findings,
    covered: &mut [usize],
) {
    let first = &parsed[indices[0]].envelope;
    for &index in &indices[1..] {
        let other = &parsed[index].envelope;
        if other.send_manifest_bytes() != first.send_manifest_bytes() {
            findings.fail(format!(
                "{label}: the send's batches carry different send manifests"
            ));
        }
    }

    let mut present: Vec<ManifestHash> = indices
        .iter()
        .map(|&index| parsed[index].envelope.manifest_hash())
        .collect();
    present.sort_unstable();
    if resolved.is_none() && present != first.send_manifest().batches {
        let listed: BTreeSet<ManifestHash> =
            first.send_manifest().batches.iter().copied().collect();
        let found: BTreeSet<ManifestHash> = present.iter().copied().collect();
        for hash in listed.difference(&found) {
            findings.fail(format!(
                "{label}: batch {} is missing from the HAR",
                hex(hash.as_bytes())
            ));
        }
        for hash in found.difference(&listed) {
            findings.fail(format!(
                "{label}: batch {} is not in the send manifest",
                hex(hash.as_bytes())
            ));
        }
        if present.len() != found.len() {
            findings.fail(format!(
                "{label}: a batch appears more than once in the HAR"
            ));
        } else if present.len() != listed.len() && found == listed {
            findings.fail(format!(
                "{label}: the HAR carries {} batches but the send manifest lists {}",
                present.len(),
                listed.len()
            ));
        }
    }

    let v4: Vec<usize> = indices
        .iter()
        .copied()
        .filter(|&index| parsed[index].envelope.version() == VERSION_V4)
        .collect();
    let session_batches: Vec<usize> = indices
        .iter()
        .copied()
        .filter(|&index| parsed[index].envelope.version() != VERSION_V4)
        .collect();
    let v6_count = session_batches
        .iter()
        .filter(|&&index| parsed[index].envelope.version() == VERSION_V6)
        .count();
    let v5_count = session_batches.len() - v6_count;
    if v4.is_empty() {
        if v5_count > 0 {
            findings.note(format!(
                "  {v5_count} version-5 batch(es), one send challenge"
            ));
        }
        if v6_count > 0 {
            findings.note(format!(
                "  {v6_count} version-6 batch(es), one send challenge"
            ));
        }
    } else if session_batches.is_empty() {
        findings.note(format!(
            "  {} version-4 batch(es) (superseded), one shared assertion",
            v4.len()
        ));
    } else {
        findings.note(format!(
            "  {} version-5 batch(es), {} version-6 batch(es) and {} version-4 batch(es) (superseded), reported separately",
            v5_count, v6_count,
            v4.len()
        ));
    }

    if !v4.is_empty() {
        let UploadEnvelope::V4(first_v4) = &parsed[v4[0]].envelope else {
            unreachable!("the v4 partition holds only v4 envelopes");
        };
        for &index in &v4[1..] {
            let UploadEnvelope::V4(other) = &parsed[index].envelope else {
                unreachable!("the v4 partition holds only v4 envelopes");
            };
            if other.assertion != first_v4.assertion {
                findings.fail(format!(
                    "{label}: the send's version-4 batches carry different assertions; the browser approved more than once"
                ));
            }
        }
        check_assertion(
            &first_v4.assertion,
            service,
            first_v4.challenge(),
            "H(nonce ‖ send manifest hash)",
            findings,
        );
    }

    if !session_batches.is_empty() {
        for &index in &session_batches {
            let upload = &parsed[index];
            if let Some(key) = upload.session {
                verify_session_signature(
                    upload.envelope.challenge(),
                    key,
                    upload
                        .envelope
                        .session_signature()
                        .expect("a session-protocol envelope carries a session signature"),
                    label,
                    findings,
                );
            } else {
                findings.review(format!(
                    "{label}: the session signatures cannot be verified; the HAR has no recorded sign-in and the state pins no session public key"
                ));
            }
        }
    }

    for &index in indices {
        let counts = resolved.is_none_or(|resolution| resolution.batches.contains(&index));
        verify_upload(&parsed[index], service, findings, covered, counts);
    }
}

struct ParsedConfirmation {
    nonce: Nonce,
    send_manifest: SendManifest,
    send_manifest_bytes: Vec<u8>,
    session_signature: SessionSignature,
    digest: Sha256Hex,
    /// The session key the recorded sign-in certified, when the HAR has one.
    session: Option<SessionPublicKey>,
    order: usize,
    response: Option<i32>,
}

fn decode_confirmation_field(value: &str, max: usize) -> Option<Vec<u8>> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value)
        .ok()?;
    (!bytes.is_empty() && bytes.len() <= max).then_some(bytes)
}

fn escaped(value: &str) -> String {
    format!("{value:?}")
}

fn print_manual_confirmation(
    confirmation: &looklab_schema::ManualConfirmation,
    findings: &mut Findings,
) {
    findings.note("  manual confirmation, owner-declared (requires human review):");
    findings.note(format!("    version: {}", confirmation.version));
    findings.note(format!(
        "    camera: {}",
        escaped(confirmation.camera.as_str())
    ));
    findings.note(format!(
        "    camera definition digest: {}",
        hex(confirmation.camera_digest.as_bytes())
    ));
    findings.note(format!(
        "    reported firmware: {}",
        escaped(confirmation.firmware.as_str())
    ));
    match &confirmation.scope {
        SchemaConfirmationScope::Complete => findings.note("    scope: complete".to_owned()),
        SchemaConfirmationScope::Controls { keys } => {
            findings.note(format!(
                "    scope: controls, {} key(s) in payload order:",
                keys.len()
            ));
            for (index, key) in keys.iter().enumerate() {
                findings.note(format!(
                    "      scope key [{index}]: {}",
                    escaped(key.as_str())
                ));
            }
        }
    }
    findings.note(format!(
        "    observations: {} in payload order:",
        confirmation.observations.len()
    ));
    for (index, observation) in confirmation.observations.iter().enumerate() {
        findings.note(format!("      observation [{index}]:"));
        findings.note(format!(
            "        key: {}",
            escaped(observation.key.as_str())
        ));
        findings.note(format!(
            "        definition digest: {}",
            hex(observation.definition_digest.as_bytes())
        ));
        match &observation.finding {
            SchemaFinding::Matches => {
                findings.note("        finding: matches the documented options".to_owned());
            }
            SchemaFinding::Corrected {
                availability,
                domain,
            } => {
                findings.note(format!(
                    "        finding: corrected, availability {availability}"
                ));
                findings.note(format!("        correction domain: {domain:?}"));
            }
        }
    }
    findings.review(format!(
        "manual confirmation {} is owner-declared: its firmware, scope, observations and correction domains are bound by the send's signed attestation but not reproduced from photographs; review the printed declarations",
        hex(confirmation.digest().as_bytes())
    ));
}

fn parse_confirmation(
    entry: &HarEntry,
    session: Option<SessionPublicKey>,
    order: usize,
    findings: &mut Findings,
) -> Option<ParsedConfirmation> {
    let request = &entry.request;
    if let Some(mime_type) = request
        .post_data
        .as_ref()
        .and_then(|post| post.mime_type.as_deref())
        && !mime_type.starts_with("application/json")
    {
        findings.fail(format!(
            "the manual confirmation's content type is {mime_type:?}, expected application/json"
        ));
    }
    let raw = match request.body() {
        Ok(body) => body,
        Err(error) => {
            findings.fail(format!(
                "the manual confirmation body could not be extracted: {error}"
            ));
            return None;
        }
    };
    let body: looklab_upload::ManualConfirmationRequest = match serde_json::from_slice(&raw) {
        Ok(body) => body,
        Err(error) => {
            findings.fail(format!(
                "the manual confirmation is not the canonical request object: {error}"
            ));
            return None;
        }
    };
    if body.canonical_bytes() != raw {
        findings.fail(
            "the manual confirmation request is not the canonical encoding: whitespace, escapes or field order differ from the builder's bytes",
        );
        return None;
    }
    if body.confirmation.canonical_bytes().len() > MAX_CONFIRMATION_BYTES {
        findings.fail("the manual confirmation payload is larger than the allowed maximum");
        return None;
    }
    if let Err(errors) = body.confirmation.validate_structure() {
        for error in &errors {
            findings.fail(format!(
                "the manual confirmation is structurally invalid: {error}"
            ));
        }
        return None;
    }
    print_manual_confirmation(&body.confirmation, findings);
    let Some(nonce_bytes) = decode_confirmation_field(&body.nonce, 32) else {
        findings.fail("the manual confirmation's nonce is not 32 base64url bytes");
        return None;
    };
    let Some(nonce) = Nonce::from_slice(&nonce_bytes) else {
        findings.fail("the manual confirmation's nonce is not 32 bytes");
        return None;
    };
    let Some(manifest_bytes) = decode_confirmation_field(&body.send_manifest, 1024 * 1024) else {
        findings.fail("the manual confirmation's send manifest is not base64url within 1 MiB");
        return None;
    };
    let (send_manifest, rest) = match postcard::take_from_bytes::<SendManifest>(&manifest_bytes) {
        Ok(value) => value,
        Err(error) => {
            findings.fail(format!(
                "the manual confirmation's send manifest is not postcard: {error}"
            ));
            return None;
        }
    };
    if !rest.is_empty() || canonical_send_manifest_bytes(&send_manifest) != manifest_bytes {
        findings.fail("the manual confirmation's send manifest is not canonical");
        return None;
    }
    if let Err(error) = send_manifest.validate(DEFAULT_MAX_BATCHES, DEFAULT_MAX_ATTESTATIONS) {
        findings.fail(format!(
            "the manual confirmation's send manifest is invalid: {error}"
        ));
        return None;
    }
    let digest = body.confirmation.digest();
    findings.note(format!(
        "  manual confirmation: {} batch(es), {} attestation(s), payload {}",
        send_manifest.batches.len(),
        send_manifest.attestations.len(),
        hex(digest.as_bytes())
    ));
    Some(ParsedConfirmation {
        nonce,
        send_manifest,
        send_manifest_bytes: manifest_bytes,
        session_signature: body.session_signature,
        digest,
        session,
        order,
        response: entry.response.as_ref().and_then(|response| response.status),
    })
}

/// The `{make}/{model}/{key}` a manual moderation path names.
fn manual_moderation_path(path: &str) -> Option<(String, String, String)> {
    let rest = path.strip_prefix("/api/manual-confirmations/")?;
    let rest = rest.strip_suffix("/moderate")?;
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() != 3 || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    Some((
        parts[0].to_owned(),
        parts[1].to_owned(),
        parts[2].to_owned(),
    ))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManualModerationBody {
    nonce: String,
    session_signature: SessionSignature,
    definition_digest: Sha256Hex,
    confirmed: bool,
    evidence: ManualModerationEvidence,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManualModerationEvidence {
    kind: ModeratorEvidenceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    description: String,
    firmware_scope: ModeratorFirmwareScope,
}

fn audit_manual_moderation(
    request: &HarRequest,
    service: &Service<'_>,
    session: Option<SessionPublicKey>,
    findings: &mut Findings,
) {
    let raw = match request.body() {
        Ok(body) => body,
        Err(error) => {
            findings.fail(format!(
                "the manual moderation body could not be extracted: {error}"
            ));
            return;
        }
    };
    let body: ManualModerationBody = match serde_json::from_slice(&raw) {
        Ok(body) => body,
        Err(error) => {
            findings.fail(format!(
                "the manual moderation is not the canonical request object: {error}"
            ));
            return;
        }
    };
    let Some((make, model, key)) = UrlParts::parse(&request.url)
        .map(|parts| parts.path().to_owned())
        .and_then(|path| manual_moderation_path(&path))
    else {
        findings.fail("the manual moderation path does not name a camera and control");
        return;
    };
    let camera = match SchemaBodyId::try_from(format!("{make}/{model}")) {
        Ok(camera) => camera,
        Err(_) => {
            findings.fail("the manual moderation path camera is not a body id");
            return;
        }
    };
    let Ok(key) = key.parse::<CapabilityKey>() else {
        findings.fail("the manual moderation path control is not a capability key");
        return;
    };
    let Some(manuals) = service.manuals else {
        findings.fail(
            "the manual moderation has no local documented manual catalog to resolve its camera",
        );
        return;
    };
    let Some(catalog_camera) = manuals.camera(&camera) else {
        findings.fail(format!(
            "the manual moderation names camera {}, which is not in the local documented manual catalog",
            escaped(camera.as_str())
        ));
        return;
    };
    let Some(capability) = catalog_camera
        .capabilities
        .iter()
        .find(|capability| capability.key == key)
    else {
        findings.fail(format!(
            "the manual moderation names control {}, which camera {} does not document",
            key.as_str(),
            escaped(camera.as_str())
        ));
        return;
    };
    if body.definition_digest != capability.definition_digest(catalog_camera) {
        findings.fail(format!(
            "the manual moderation definition_digest does not match the local catalog's definition for control {}",
            key.as_str()
        ));
        return;
    }
    if body.evidence.description != body.evidence.description.trim() {
        findings.fail(
            "the manual moderation evidence description is not trimmed, so the server would sign different bytes",
        );
        return;
    }
    let canonical_request = serde_json::to_vec(&body).unwrap_or_default();
    if canonical_request != raw {
        findings.fail(
            "the manual moderation is not the canonical encoding: whitespace, escapes or field order differ from the builder's bytes",
        );
        return;
    }
    let url = match body.evidence.url.as_deref().map(ManualUrl::new).transpose() {
        Ok(url) => url,
        Err(_) => {
            findings.fail("the manual moderation evidence URL is not a manual URL");
            return;
        }
    };
    let moderation = ManualModeration {
        camera,
        key,
        definition_digest: body.definition_digest,
        confirmed: body.confirmed,
        evidence: ModeratorEvidence {
            kind: body.evidence.kind,
            url,
            description: body.evidence.description,
            firmware_scope: body.evidence.firmware_scope,
        },
    };
    let canonical = moderation.canonical_bytes();
    let Some(nonce) =
        decode_confirmation_field(&body.nonce, 32).and_then(|bytes| Nonce::from_slice(&bytes))
    else {
        findings.fail("the manual moderation's nonce is not 32 base64url bytes");
        return;
    };
    let digest = request_digest(RequestDomain::ModerateManualConfirmation, &canonical);
    match session {
        Some(key) => {
            verify_session_signature(
                Challenge::new(&nonce, &digest),
                key,
                &body.session_signature,
                "manual moderation",
                findings,
            );
        }
        None => findings.review(
            "the manual moderation's session signature cannot be verified; the HAR has no recorded sign-in and the state pins no session public key",
        ),
    }
}

fn audit_withdrawal(
    request: &HarRequest,
    service: &Service<'_>,
    session: Option<SessionPublicKey>,
    findings: &mut Findings,
) {
    let raw = match request.body() {
        Ok(body) => body,
        Err(error) => {
            findings.fail(format!(
                "the manual confirmation withdrawal body could not be extracted: {error}"
            ));
            return;
        }
    };
    let body: ManualWithdrawalRequest = match serde_json::from_slice(&raw) {
        Ok(body) => body,
        Err(error) => {
            findings.fail(format!(
                "the manual confirmation withdrawal is not the canonical request object: {error}"
            ));
            return;
        }
    };
    if body.canonical_bytes() != raw {
        findings.fail(
            "the manual confirmation withdrawal is not the canonical encoding: whitespace, escapes or field order differ from the builder's bytes",
        );
        return;
    }
    let Some(manuals) = service.manuals else {
        findings.fail(
            "the manual confirmation withdrawal has no local documented manual catalog to resolve its camera",
        );
        return;
    };
    let Some(camera) = manuals.camera(&body.camera) else {
        findings.fail(format!(
            "the manual confirmation withdrawal names camera {}, which is not in the local documented manual catalog",
            escaped(body.camera.as_str())
        ));
        return;
    };
    findings.note(format!(
        "  withdrawal target: {} ({} {})",
        escaped(camera.id.as_str()),
        escaped(&camera.make),
        escaped(&camera.model)
    ));
    let Some(nonce) =
        decode_confirmation_field(&body.nonce, 32).and_then(|bytes| Nonce::from_slice(&bytes))
    else {
        findings.fail("the manual confirmation withdrawal's nonce is not 32 base64url bytes");
        return;
    };
    let digest = request_digest(
        RequestDomain::WithdrawManualConfirmation,
        body.camera.as_str().as_bytes(),
    );
    match session {
        Some(key) => {
            verify_session_signature(
                Challenge::new(&nonce, &digest),
                key,
                &body.session_signature,
                "manual confirmation withdrawal",
                findings,
            );
        }
        None => findings.review(
            "the manual confirmation withdrawal's session signature cannot be verified; the HAR has no recorded sign-in and the state pins no session public key",
        ),
    }
}

fn verify_confirmations(
    parsed: &[ParsedUpload],
    sends: &BTreeMap<[u8; 32], Vec<usize>>,
    confirmations: &[ParsedConfirmation],
    resolved: &BTreeMap<[u8; 32], SendResolution>,
    findings: &mut Findings,
) {
    let mut by_send: BTreeMap<[u8; 32], Vec<&ParsedConfirmation>> = BTreeMap::new();
    for confirmation in confirmations {
        by_send
            .entry(*confirmation.nonce.as_bytes())
            .or_default()
            .push(confirmation);
    }
    let mut nonces: BTreeSet<[u8; 32]> = sends.keys().copied().collect();
    nonces.extend(by_send.keys().copied());
    for nonce in nonces {
        let nonce = Nonce::from_bytes(nonce);
        let list = by_send
            .get(nonce.as_bytes())
            .map(|list| list.as_slice())
            .unwrap_or(&[]);
        let label = format!("send {}", hex(&nonce.as_bytes()[..4]));
        if !list.is_empty() {
            findings.note("");
            findings.note(format!(
                "{label}: {} manual confirmation request(s)",
                list.len()
            ));
        }
        let manifest: &SendManifest = match sends.get(nonce.as_bytes()) {
            Some(indices) => {
                let upload = &parsed[indices[0]].envelope;
                for confirmation in list {
                    if confirmation.send_manifest_bytes != upload.send_manifest_bytes() {
                        findings.fail(format!(
                            "{label}: a manual confirmation carries a different send manifest than the uploads"
                        ));
                    }
                }
                upload.send_manifest()
            }
            None => {
                let Some(first) = list.first() else {
                    continue;
                };
                if !resolved.contains_key(nonce.as_bytes())
                    && !first.send_manifest.batches.is_empty()
                {
                    findings.fail(format!(
                        "{label}: the send manifest declares {} batch(es) but the HAR has no upload for them",
                        first.send_manifest.batches.len()
                    ));
                }
                for confirmation in list {
                    if confirmation.send_manifest_bytes != first.send_manifest_bytes {
                        findings.fail(format!(
                            "{label}: the send's manual confirmations carry different send manifests"
                        ));
                    }
                }
                &first.send_manifest
            }
        };
        let challenge = Challenge::for_send(&nonce, &send_manifest_hash(manifest));
        for confirmation in list {
            if let Some(key) = confirmation.session {
                verify_session_signature(
                    challenge,
                    key,
                    &confirmation.session_signature,
                    &label,
                    findings,
                );
            } else {
                findings.review(format!(
                    "{label}: the manual confirmations' session signatures cannot be verified; the HAR has no recorded sign-in and the state pins no session public key"
                ));
            }
        }
        let declared: BTreeSet<[u8; 32]> = manifest
            .attestations
            .iter()
            .map(|hash| *hash.as_bytes())
            .collect();
        let submitted: BTreeSet<[u8; 32]> = list
            .iter()
            .map(|confirmation| *confirmation.digest.as_bytes())
            .collect();
        for digest in declared
            .difference(&submitted)
            .filter(|_| !resolved.contains_key(nonce.as_bytes()))
        {
            findings.fail(format!(
                "{label}: the send manifest lists attestation {} but the HAR has no manual confirmation for it",
                hex(digest)
            ));
        }
        for digest in submitted.difference(&declared) {
            findings.fail(format!(
                "{label}: manual confirmation {} is not in the send manifest",
                hex(digest)
            ));
        }
        if !resolved.contains_key(nonce.as_bytes()) && submitted.len() != list.len() {
            findings.fail(format!(
                "{label}: a manual confirmation appears more than once in the HAR"
            ));
        }
    }
}

fn verify_upload(
    upload: &ParsedUpload,
    service: &Service<'_>,
    findings: &mut Findings,
    covered: &mut [usize],
    counts: bool,
) {
    let envelope = &upload.envelope;
    let selected = select_images(
        envelope.manifest(),
        envelope.pending_mode(),
        service.reproduced,
        findings,
    );
    let images = selected.as_ref().map(|indices| {
        indices
            .iter()
            .map(|&index| &service.reproduced[index])
            .collect::<Vec<_>>()
    });
    if counts && let Some(indices) = &selected {
        for &index in indices {
            covered[index] += 1;
            if covered[index] > 1 {
                findings.fail(format!(
                    "the reproduced image {index} appears in more than one upload; each prepared image belongs to one batch"
                ));
            }
        }
    }
    if let Some(images) = &images {
        findings.note(format!(
            "  images: {} of {} reproduced, in the manifest's order",
            images.len(),
            service.reproduced.len()
        ));
        let expected_mode = if envelope.version() == VERSION_V6 {
            let evidence = images
                .iter()
                .map(|image| image.dr_priority.filter(|evidence| evidence.is_present()))
                .collect::<Option<Vec<_>>>();
            if let Some(evidence) = evidence {
                Some(PendingMode::DynamicRangePriority(evidence))
            } else {
                findings
                    .fail("version-6 upload lacks DR Priority evidence in the reproduced JPEGs");
                None
            }
        } else {
            if images.iter().any(|image| {
                image
                    .dr_priority
                    .is_some_and(|evidence| evidence.is_present())
            }) {
                findings.note("  WARNING: legacy ordinary manifest: DR Priority evidence is present in the source JPEGs but was not represented by this historical protocol");
            }
            None
        };
        if envelope.pending_mode() != expected_mode.as_ref() {
            findings
                .fail("the manifest's DR Priority evidence does not match the reproduced JPEGs");
        }
        match upload_declared(service, images, findings) {
            Some(declared) => {
                let card_family = match &declared.intent {
                    Intent::Card(CardDeclaration::Tagged(tag)) => {
                        LookId::new(tag.look_slug.as_str()).ok()
                    }
                    _ => None,
                };
                let inputs = DerivationInputs {
                    version: service.snapshot,
                    declarations: service.declarations,
                    manuals: service.manuals,
                    card: matches!(declared.intent, Intent::Card(_)),
                    card_family: card_family.as_ref(),
                    card_render_class: matches!(declared.intent, Intent::Card(_))
                        .then_some(envelope.manifest().render_class),
                    dr_priority: envelope.version() == VERSION_V6,
                };
                let derived = derive_batch(
                    images,
                    service.bodies,
                    &inputs,
                    &service.declaration_use,
                    findings,
                );
                print_batch_fields(derived.as_ref(), &declared, service.bodies, findings);
                if let Some(fields) = &derived {
                    if fields.render_class == RenderClass::Monochrome
                        && service.monochrome_authorization.is_none()
                    {
                        findings.fail(
                            "the upload includes a monochrome batch, but --monochrome-authorization model-development-180-days was not declared",
                        );
                    }
                    let expected = expected_manifest(
                        fields,
                        &declared,
                        images,
                        service.monochrome_authorization,
                    );
                    check_images(envelope, &expected, images, service, findings);
                } else {
                    findings.fail(
                        "the manifest cannot be reproduced: the batch fields are not determined",
                    );
                }
            }
            None => findings.fail(
                "the manifest cannot be reproduced: the upload's declared intent is not determined",
            ),
        }
    } else {
        findings.fail("the manifest cannot be reproduced: the upload's images are not reproduced");
    }

    check_pow(envelope, service, findings);
    check_serial(upload, service, findings);
}

/// The reproduced images one upload names, in its manifest's order.
fn select_images(
    manifest: &BatchManifest,
    pending_mode: Option<&PendingMode>,
    reproduced: &[ReproducedImage],
    findings: &mut Findings,
) -> Option<Vec<usize>> {
    if manifest.images.is_empty() {
        findings.fail("the upload names no image");
        return None;
    }
    let mut used = vec![false; reproduced.len()];
    let mut selected = Vec::with_capacity(manifest.images.len());
    let mut last: Option<usize> = None;
    for (position, recorded) in manifest.images.iter().enumerate() {
        let evidence =
            pending_mode.map(|PendingMode::DynamicRangePriority(evidence)| evidence[position]);
        let matches = |image: &ReproducedImage| {
            image.matches(recorded) && evidence.is_none_or(|raw| image.dr_priority == Some(raw))
        };
        let matching: Vec<usize> = reproduced
            .iter()
            .enumerate()
            .filter(|(index, image)| !used[*index] && matches(image))
            .map(|(index, _)| index)
            .collect();
        let Some(&chosen) = matching
            .iter()
            .find(|&&index| last.is_none_or(|last| index > last))
        else {
            if matching.is_empty() {
                if reproduced.iter().any(matches) {
                    findings.fail(format!(
                        "image {position} repeats a reproduced image; one upload carries each prepared image once"
                    ));
                } else if evidence.is_some()
                    && reproduced.iter().any(|image| image.matches(recorded))
                {
                    findings.fail(format!("image {position}: the manifest's DR Priority evidence does not match the reproduced JPEGs"));
                } else {
                    findings.fail(format!(
                        "image {position} does not match any reproduced image; its blob, metadata or re-render group differs"
                    ));
                }
            } else {
                findings.fail(format!(
                    "image {position} is out of the reproduced order: the files put it before image {}",
                    last.unwrap_or_default()
                ));
            }
            return None;
        };
        used[chosen] = true;
        last = Some(chosen);
        selected.push(chosen);
    }
    Some(selected)
}

impl ReproducedImage {
    fn matches(&self, recorded: &ManifestImage) -> bool {
        self.blob_sha256 == recorded.blob_sha256
            && self.metadata == recorded.meta
            && self
                .rerender_group
                .map(looklab_upload::RerenderGroupId::new)
                == recorded.rerender_group
    }
}

fn check_images(
    envelope: &UploadEnvelope,
    expected: &BatchManifest,
    images: &[&ReproducedImage],
    service: &Service<'_>,
    findings: &mut Findings,
) {
    let manifest = envelope.manifest();
    let manifest_bytes = envelope.manifest_bytes();
    let blobs = envelope.blobs();
    if let Err(error) = service.bodies.at(manifest.community_snapshot_version) {
        findings.fail(format!(
            "the manifest names community snapshot {}: {error}; --data has up to {}",
            manifest.community_snapshot_version,
            service.bodies.current_version()
        ));
    }

    let request = BuildManifestRequest {
        kind: expected.kind,
        intent: expected.intent.clone(),
        render_class: expected.render_class,
        monochrome_authorization: expected.monochrome_authorization,
        body: expected.body.clone(),
        firmware: expected.firmware_version.clone(),
        sim: expected.sim_key.clone(),
        community_snapshot_version: expected.community_snapshot_version,
        settings: expected.settings.clone(),
        images: images
            .iter()
            .map(|image| ManifestImageInput {
                metadata: image.metadata.clone(),
                dr_priority: if envelope.version() == VERSION_V6 {
                    image.dr_priority
                } else {
                    None
                },
                rerender_group: image.rerender_group,
                blob: image.blob.clone(),
                kind: BlobKind::Samples,
            })
            .collect(),
        nonce: envelope.nonce(),
    };
    match service.module.build_manifest(&request) {
        Ok(response) => {
            let expected_version = if envelope.version() == VERSION_V4 {
                VERSION
            } else {
                envelope.version()
            };
            if response.version == expected_version
                && response.manifest_bytes == manifest_bytes
                && manifest == expected
            {
                findings.note("  manifest: reproduced and declared fields match, byte for byte");
            } else {
                findings.fail(format!(
                    "the manifest does not match the reproduced and declared manifest ({} bytes, {} expected)",
                    manifest_bytes.len(),
                    response.manifest_bytes.len()
                ));
                let differences = manifest_differences(manifest, expected);
                for difference in differences {
                    findings.fail(format!("manifest: {difference}"));
                }
            }
        }
        Err(error) => {
            findings.fail(format!(
                "the prep module could not rebuild the manifest: {error}"
            ));
        }
    }

    let mut blobs_match = blobs.len() == images.len();
    for (index, (site_blob, ours)) in blobs.iter().zip(images).enumerate() {
        if site_blob != &ours.blob {
            blobs_match = false;
            findings.fail(format!(
                "blob {index} differs from the reproduced sample blob"
            ));
        }
    }
    if blobs_match {
        findings.note(format!(
            "  blobs: {} of {} reproduced byte for byte",
            blobs.len(),
            images.len()
        ));
    }
}

fn manifest_differences(site: &BatchManifest, expected: &BatchManifest) -> Vec<String> {
    let mut differences = Vec::new();
    if site.kind != expected.kind {
        differences.push(format!(
            "kind is {:?}, declared {:?}",
            site.kind, expected.kind
        ));
    }
    if site.intent != expected.intent {
        differences.push(format!(
            "intent is {:?}, declared {:?}",
            site.intent, expected.intent
        ));
    }
    if site.render_class != expected.render_class {
        differences.push(format!(
            "render class is {:?}, reproduced {:?}",
            site.render_class, expected.render_class
        ));
    }
    if site.monochrome_authorization != expected.monochrome_authorization {
        differences.push(format!(
            "monochrome authorization is {:?}, expected {:?}",
            site.monochrome_authorization, expected.monochrome_authorization
        ));
    }
    if site.body != expected.body {
        differences.push(format!(
            "body is {}, reproduced {}",
            site.body, expected.body
        ));
    }
    if site.firmware_version != expected.firmware_version {
        differences.push(format!(
            "firmware version is {}, reproduced {}",
            site.firmware_version, expected.firmware_version
        ));
    }
    if site.sim_key != expected.sim_key {
        differences.push(format!(
            "sim key is {}, reproduced {}",
            site.sim_key, expected.sim_key
        ));
    }
    if site.community_snapshot_version != expected.community_snapshot_version {
        differences.push(format!(
            "community snapshot is {}, the files' snapshot is {}",
            site.community_snapshot_version, expected.community_snapshot_version
        ));
    }
    if site.settings != expected.settings {
        differences.push(format!(
            "control settings are {} entries, reproduced and declared {}",
            site.settings.entries().len(),
            expected.settings.entries().len()
        ));
        for entry in site.settings.entries() {
            let ours = expected
                .settings
                .entries()
                .iter()
                .find(|candidate| candidate.key == entry.key);
            match ours {
                None => differences.push(format!(
                    "setting {} = {} is neither reproduced nor declared",
                    entry.key,
                    entry.step.get()
                )),
                Some(ours) if ours.step != entry.step => {
                    differences.push(format!(
                        "setting {} = {}, expected {}",
                        entry.key,
                        entry.step.get(),
                        ours.step.get()
                    ));
                }
                Some(ours) if ours.source != entry.source => {
                    differences.push(format!(
                        "setting {} is {}, expected {}",
                        entry.key, entry.source, ours.source
                    ));
                }
                Some(_) => {}
            }
        }
        for entry in expected.settings.entries() {
            if !site
                .settings
                .entries()
                .iter()
                .any(|candidate| candidate.key == entry.key)
            {
                differences.push(format!(
                    "setting {} = {} is missing",
                    entry.key,
                    entry.step.get()
                ));
            }
        }
    }
    if site.images.len() != expected.images.len() {
        differences.push(format!(
            "{} image(s), reproduced {}",
            site.images.len(),
            expected.images.len()
        ));
    }
    for (index, (a, b)) in site.images.iter().zip(&expected.images).enumerate() {
        if a.meta != b.meta {
            differences.push(format!("image {index} metadata differs"));
        }
        if a.rerender_group != b.rerender_group {
            differences.push(format!("image {index} re-render group differs"));
        }
        if a.blob_sha256 != b.blob_sha256 {
            differences.push(format!("image {index} blob hash differs"));
        }
        if a.blob_kind != b.blob_kind {
            differences.push(format!("image {index} blob kind differs"));
        }
    }
    differences
}

/// Structural WebAuthn checks against `challenge`; returns whether some supported
/// signature algorithm passed.
fn check_assertion(
    assertion: &WebAuthnAssertion,
    service: &Service<'_>,
    challenge: Challenge,
    challenge_name: &str,
    findings: &mut Findings,
) -> bool {
    let expected = ExpectedAssertion {
        challenge,
        origin: service.origin.0.as_str(),
        rp_id: service.rp_id,
        algorithm: SignatureAlgorithm::Ecdsa,
        top_origin: None,
    };
    let mut failures = BTreeSet::new();
    for algorithm in [
        SignatureAlgorithm::Ecdsa,
        SignatureAlgorithm::Ed25519,
        SignatureAlgorithm::Rsa,
    ] {
        let verdict = check_structure(
            assertion,
            &ExpectedAssertion {
                algorithm,
                ..expected
            },
        );
        match verdict {
            StructuralVerdict::Pass => {
                findings.note(webauthn_line(service, algorithm));
                findings.note(format!(
                    "  challenge: {challenge_name} matches client_data_json"
                ));
                return true;
            }
            StructuralVerdict::ReviewNeeded {
                unknown_client_data_keys,
                non_canonical_client_data,
                top_origin,
                extensions,
            } => {
                findings.note(webauthn_line(service, algorithm));
                findings.note(format!(
                    "  challenge: {challenge_name} matches client_data_json"
                ));
                for extra in unknown_client_data_keys {
                    findings.review(format!(
                        "client_data_json key {:?} appears in full: {}",
                        extra.key, extra.raw_json
                    ));
                }
                if let Some(raw) = non_canonical_client_data {
                    findings.review(format!(
                        "client_data_json is not the WebAuthn serialization, bytes in full: {raw:?}"
                    ));
                }
                match top_origin {
                    Some(TopOriginReview::Unexpected(origin)) => findings.review(format!(
                        "client_data_json topOrigin {:?} has no expected value",
                        origin
                    )),
                    Some(TopOriginReview::Missing) => {
                        findings.review("client_data_json has no expected topOrigin")
                    }
                    None => {}
                }
                if let Some(extensions) = extensions {
                    for entry in extensions.entries {
                        findings.review(format!(
                            "authenticator extension {:?}: {:?}",
                            entry.key, entry.value
                        ));
                    }
                }
                return true;
            }
            StructuralVerdict::Fail(error) => {
                failures.insert(error.to_string());
            }
        }
    }
    findings.fail(format!(
        "webauthn: {}",
        failures.into_iter().collect::<Vec<_>>().join("; ")
    ));
    false
}

fn webauthn_line(service: &Service<'_>, algorithm: SignatureAlgorithm) -> String {
    let signature = match algorithm {
        SignatureAlgorithm::Ecdsa => "ECDSA (DER)",
        SignatureAlgorithm::Ed25519 => "Ed25519 (64 bytes)",
        SignatureAlgorithm::Rsa => "RSA (key size)",
    };
    format!(
        "  webauthn: type webauthn.get, origin {}, crossOrigin false, rpIdHash sha256({}), user present, attested credential data absent, {signature} signature well formed",
        service.origin, service.rp_id
    )
}

fn check_pow(envelope: &UploadEnvelope, service: &Service<'_>, findings: &mut Findings) {
    let n_images = u32::try_from(envelope.manifest().images.len()).unwrap_or(u32::MAX);
    let pow = match envelope {
        UploadEnvelope::Session(envelope) => &envelope.pow,
        UploadEnvelope::V4(envelope) => &envelope.pow,
    };
    match verify_pow(&envelope.pow_challenge(), n_images, &service.pow, pow) {
        Ok(()) => {
            let bits = service.pow.difficulty_bits(n_images).unwrap_or(0);
            findings.note(format!(
                "  proof of work: {} of {} sub-puzzles verified at {bits} leading zero bits",
                pow.iter().count(),
                looklab_upload::POW_K
            ));
        }
        Err(error) => findings.fail(format!("proof of work: {error}")),
    }
}

fn check_serial(upload: &ParsedUpload, service: &Service<'_>, findings: &mut Findings) {
    let mut candidates = vec![(None, None)];
    for &(name, serial) in service.serials {
        candidates.push((Some(name), Some(serial)));
    }
    let mut matched = None;
    for (name, serial) in &candidates {
        let bytes = match &upload.envelope {
            UploadEnvelope::Session(envelope) => {
                let parts = EnvelopeParts {
                    nonce: envelope.nonce,
                    send_manifest: &envelope.send_manifest,
                    manifest: &envelope.manifest,
                    session_signature: &envelope.session_signature,
                    pow: &envelope.pow,
                    serial: *serial,
                    blobs: &envelope.blobs,
                };
                encode_envelope_versioned(&parts, envelope.pending_mode.as_ref())
            }
            UploadEnvelope::V4(envelope) => encode_envelope_v4(envelope, *serial),
        };
        if bytes.as_slice() == upload.body {
            matched = Some(*name);
            break;
        }
    }
    match matched {
        Some(None) => findings.note("  serial: absent"),
        Some(Some(name)) => {
            findings.note(format!("  serial: matches the EXIF serial of {name}"));
        }
        None => findings.fail("the serial matches no input file's EXIF serial"),
    }
}

/// Re-encodes a version-4 envelope, which only `verify-payload` still reads.
fn encode_envelope_v4(envelope: &EnvelopeV4, serial: Option<&UploadSerial>) -> Vec<u8> {
    let send_manifest_bytes = canonical_send_manifest_bytes(&envelope.send_manifest);
    let manifest_bytes = canonical_manifest_bytes(&envelope.manifest);
    let mut out = Vec::new();
    out.extend_from_slice(&looklab_upload::MAGIC);
    out.extend_from_slice(&VERSION_V4.to_le_bytes());
    out.extend_from_slice(envelope.nonce.as_bytes());
    out.extend_from_slice(&(send_manifest_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&send_manifest_bytes);
    out.extend_from_slice(&(manifest_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&manifest_bytes);
    let assertion = &envelope.assertion;
    out.push(assertion.credential_id.len() as u8);
    out.extend_from_slice(&assertion.credential_id);
    for part in [
        &assertion.authenticator_data,
        &assertion.client_data_json,
        &assertion.signature,
    ] {
        out.extend_from_slice(&(part.len() as u16).to_le_bytes());
        out.extend_from_slice(part);
    }
    out.push(looklab_upload::POW_K as u8);
    for solution in envelope.pow.iter() {
        out.extend_from_slice(&solution.to_le_bytes());
    }
    match serial {
        Some(serial) => serial.write_envelope_field(&mut out),
        None => out.push(0),
    }
    out.extend_from_slice(&(envelope.blobs.len() as u16).to_le_bytes());
    for blob in &envelope.blobs {
        out.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        out.extend_from_slice(blob);
    }
    out
}

fn verify_session_value(
    value: &[u8; 32],
    key: SessionPublicKey,
    signature: &SessionSignature,
    what: &str,
    findings: &mut Findings,
) -> bool {
    let verifying_key = match VerifyingKey::from_sec1_bytes(key.as_bytes()) {
        Ok(key) => key,
        Err(error) => {
            findings.fail(format!(
                "{what}: the session public key is not a P-256 point: {error}"
            ));
            return false;
        }
    };
    let signature = match Signature::from_slice(signature.as_bytes()) {
        Ok(signature) => signature,
        Err(error) => {
            findings.fail(format!(
                "{what}: the session signature is not a 64-byte ECDSA P-256 signature: {error}"
            ));
            return false;
        }
    };
    match verifying_key.verify(value, &signature) {
        Ok(()) => {
            findings.note(format!(
                "  session signature: {what} verifies against the certified key"
            ));
            true
        }
        Err(_) => {
            findings.fail(format!(
                "{what}: the session signature is not by the certified session key"
            ));
            false
        }
    }
}

fn verify_session_signature(
    challenge: Challenge,
    key: SessionPublicKey,
    signature: &SessionSignature,
    what: &str,
    findings: &mut Findings,
) -> bool {
    verify_session_value(challenge.as_bytes(), key, signature, what, findings)
}

fn reproduce(
    groups: &[Group],
    seeds: &SeedFile,
    module: &ModuleHost,
    findings: &mut Findings,
) -> Vec<ReproducedImage> {
    let version = seeds.prior_transform_version().get();
    let mut images = Vec::new();
    let mut names = BTreeMap::new();
    for file in groups.iter().flat_map(Group::files) {
        *names.entry(file.name.trim()).or_insert(0usize) += 1;
    }
    if seeds.entries().iter().any(|entry| {
        entry.accepted_jpegs.is_some()
            && !groups
                .iter()
                .any(|group| group.raw.name.trim() == entry.key.as_str())
    }) {
        findings.fail("the seed file records accepted JPEGs for a RAW not supplied");
    }
    for group in groups {
        findings.note("");
        findings.note(group.raw.name.clone());
        let Some(key) = LocalImageKey::new(&group.raw.name) else {
            findings.fail(format!("{} is not a usable seed-file key", group.raw.name));
            continue;
        };
        let Some(seed) = seeds.seed_for(&key) else {
            findings.fail(format!("the seed file has no entry for {}", group.raw.name));
            continue;
        };
        let jpegs = match group.replay_jpegs(seeds.members_for(&key), &names) {
            Ok(jpegs) => jpegs,
            Err(error) => {
                findings.fail(format!("{}: {error}", group.raw.name));
                continue;
            }
        };
        if jpegs.is_empty() {
            findings.note("  no render to prepare");
            continue;
        }
        match module.prepare(&group.raw, &jpegs, version, *seed.as_bytes()) {
            Ok(response) => {
                findings.note(format!("  prepared {} image(s)", response.images.len()));
                for image in response.images {
                    images.push(ReproducedImage {
                        blob_sha256: sha256(&image.blob),
                        metadata: image.metadata,
                        dr_priority: image.dr_priority,
                        rerender_group: image.rerender_group,
                        blob: image.blob,
                    });
                }
            }
            Err(error) => findings.fail(undecodable(&group.raw.name, &error)),
        }
    }
    images
}

fn undecodable(name: &str, failure: &ModuleFailure) -> String {
    match failure {
        ModuleFailure::Trapped => format!("{name}: undecodable (the prep module trapped)"),
        other => format!("{name}: the prep module failed: {other}"),
    }
}

fn record_session(
    state: &mut Option<VerifyState>,
    session: &RunSession,
    state_path: &Path,
    origin: &Origin,
    rp_id: &str,
    findings: &mut Findings,
) -> Result<()> {
    let Some(credential_id) = &session.credential_id else {
        return Ok(());
    };
    let id = hex(credential_id);
    let existing = state.as_ref().and_then(|state| state.record(origin, rp_id));
    let is_new = existing.is_none();
    findings.note("");
    match existing {
        None => findings.note(format!(
            "credential id: {id} recorded in {} on first use",
            state_path.display()
        )),
        Some(existing) if existing.credential_id == id => findings.note(format!(
            "credential id: {id} matches the value {} recorded earlier",
            state_path.display()
        )),
        Some(existing) => {
            findings.fail(format!(
                "the credential id {id} differs from {}, which {} records for this site",
                existing.credential_id,
                state_path.display()
            ));
            return Ok(());
        }
    }
    let public_key = session.public_key.map(SessionPublicKey::to_base64url);
    let token_hash = session
        .token
        .as_ref()
        .map(|token| hex(&sha256(token.as_bytes())));
    if let Some(public_key) = &public_key {
        findings.note(format!(
            "session public key: {public_key} recorded in {} for this sign-in",
            state_path.display()
        ));
    }
    if let Some(token_hash) = &token_hash {
        findings.note(format!(
            "session token: SHA-256 {token_hash} recorded in {} for this sign-in",
            state_path.display()
        ));
    }
    if findings.status() == Status::Fail {
        return Ok(());
    }
    let state = state.get_or_insert_with(VerifyState::default);
    if is_new {
        state.credentials.push(CredentialRecord {
            rp_id: rp_id.to_owned(),
            origin: origin.0.clone(),
            credential_id: id,
            public_key: public_key.clone(),
            session_token_sha256: token_hash.clone(),
        });
    } else if let Some(record) = state
        .credentials
        .iter_mut()
        .find(|record| record.origin == origin.0 && record.rp_id == rp_id)
    {
        if public_key.is_some() {
            record.public_key = public_key;
        }
        if token_hash.is_some() {
            record.session_token_sha256 = token_hash;
        }
    }
    state
        .credentials
        .sort_by(|a, b| (&a.rp_id, &a.origin).cmp(&(&b.rp_id, &b.origin)));
    let json = serde_json::to_string_pretty(state).context("serialising the state file")?;
    crate::write(state_path, json.as_bytes())?;
    Ok(())
}

fn pow_params(args: &VerifyPayloadArgs) -> PowParams {
    let defaults = PowParams::default();
    PowParams {
        memory_kib: args.pow_memory_kib.unwrap_or(defaults.memory_kib),
        iterations: args.pow_iterations.unwrap_or(defaults.iterations),
        difficulty_bits_per_image: args
            .pow_difficulty
            .unwrap_or(defaults.difficulty_bits_per_image),
    }
}

fn state_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME") {
        return Ok(PathBuf::from(dir).join("looklab/verify.json"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        return Ok(PathBuf::from(home).join(".local/state/looklab/verify.json"));
    }
    bail!("set --state, or XDG_STATE_HOME or HOME so the credential id has somewhere to live")
}

#[derive(Debug, Deserialize, serde::Serialize)]
struct VerifyState {
    format: String,
    #[serde(default)]
    credentials: Vec<CredentialRecord>,
}

impl Default for VerifyState {
    fn default() -> Self {
        Self {
            format: STATE_FORMAT.to_owned(),
            credentials: Vec::new(),
        }
    }
}

impl VerifyState {
    fn load(path: &Path) -> Result<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let state: Self =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if state.format != STATE_FORMAT {
            bail!("{} is not a verify-payload state file", path.display());
        }
        Ok(Some(state))
    }

    fn record(&self, origin: &Origin, rp_id: &str) -> Option<&CredentialRecord> {
        self.credentials
            .iter()
            .find(|record| record.origin == origin.0 && record.rp_id == rp_id)
    }
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
struct CredentialRecord {
    rp_id: String,
    origin: String,
    credential_id: String,
    /// The 65-byte session public key the last recorded sign-in certified.
    #[serde(default)]
    public_key: Option<String>,
    /// SHA-256 of the session token the last recorded sign-in issued.
    #[serde(default)]
    session_token_sha256: Option<String>,
}

impl CredentialRecord {
    fn session_key(&self) -> Option<SessionPublicKey> {
        self.public_key
            .as_deref()
            .and_then(SessionPublicKey::from_base64url)
    }
}

struct ModuleHost {
    engine: Engine,
    module: Module,
    version: VersionResponse,
}

// ABI 3 preceded DR Priority. Postcard is positional: the missing fields cannot
// be recovered with serde defaults or by decoding the current response layout.
// These are the exact ABI 3 layouts for the operations used by this verifier.
#[derive(Deserialize)]
enum Abi3Response {
    Version(VersionResponse),
    Prepare(Abi3PrepareResponse),
    BuildManifest(Abi3BuildManifestResponse),
}

#[derive(Deserialize)]
struct Abi3PrepareResponse {
    images: Vec<Abi3PreparedImage>,
}

#[derive(Deserialize)]
struct Abi3PreparedImage {
    blob: Vec<u8>,
    metadata: ManifestMetadata,
    removed: Vec<String>,
    rerender_group: Option<[u8; 16]>,
    alignment: AlignmentSummary,
}

impl From<Abi3PrepareResponse> for PrepareResponse {
    fn from(response: Abi3PrepareResponse) -> Self {
        Self {
            images: response
                .images
                .into_iter()
                .map(|image| PreparedImageView {
                    blob: image.blob,
                    metadata: image.metadata,
                    dr_priority: None,
                    removed: image.removed,
                    rerender_group: image.rerender_group,
                    alignment: image.alignment,
                })
                .collect(),
        }
    }
}

#[derive(Serialize)]
struct Abi3ManifestImageInput<'a> {
    metadata: &'a ManifestMetadata,
    rerender_group: Option<[u8; 16]>,
    blob: &'a [u8],
    kind: BlobKind,
}

#[derive(Serialize)]
struct Abi3BuildManifestRequest<'a> {
    kind: ContributionKind,
    intent: &'a Intent,
    render_class: RenderClass,
    monochrome_authorization: Option<MonochromeAuthorization>,
    body: &'a BodyId,
    firmware: &'a FirmwareVersionString,
    sim: &'a SimKey,
    community_snapshot_version: CommunitySnapshotVersion,
    settings: &'a ControlSettings,
    images: Vec<Abi3ManifestImageInput<'a>>,
    nonce: Nonce,
}

impl<'a> TryFrom<&'a BuildManifestRequest> for Abi3BuildManifestRequest<'a> {
    type Error = ModuleFailure;

    fn try_from(request: &'a BuildManifestRequest) -> Result<Self, Self::Error> {
        let images = request
            .images
            .iter()
            .map(|image| {
                if image.dr_priority.is_some() {
                    return Err(ModuleFailure::Protocol(
                        "prep ABI 3 cannot encode DR Priority evidence".to_owned(),
                    ));
                }
                Ok(Abi3ManifestImageInput {
                    metadata: &image.metadata,
                    rerender_group: image.rerender_group,
                    blob: &image.blob,
                    kind: image.kind,
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            kind: request.kind,
            intent: &request.intent,
            render_class: request.render_class,
            monochrome_authorization: request.monochrome_authorization,
            body: &request.body,
            firmware: &request.firmware,
            sim: &request.sim,
            community_snapshot_version: request.community_snapshot_version,
            settings: &request.settings,
            images,
            nonce: request.nonce,
        })
    }
}

#[derive(Deserialize)]
struct Abi3BuildManifestResponse {
    manifest_bytes: Vec<u8>,
    manifest_hash: ManifestHash,
    challenge: Challenge,
}

impl From<Abi3BuildManifestResponse> for BuildManifestResponse {
    fn from(response: Abi3BuildManifestResponse) -> Self {
        Self {
            version: VERSION,
            manifest_bytes: response.manifest_bytes,
            manifest_hash: response.manifest_hash,
            challenge: response.challenge,
        }
    }
}

struct ModuleInstance {
    store: Store<()>,
    memory: wasmtime::Memory,
    alloc: wasmtime::TypedFunc<u32, u32>,
    free: wasmtime::TypedFunc<(u32, u32), ()>,
    call: wasmtime::TypedFunc<(u32, u32, u32), u64>,
}

#[derive(Debug, thiserror::Error)]
enum ModuleFailure {
    #[error("the prep module trapped")]
    Trapped,
    #[error("{0}")]
    Wasmtime(wasmtime::Error),
    #[error("the module reported: {0}")]
    Reported(ModuleError),
    #[error("{0}")]
    Protocol(String),
}

fn wasm_failure(error: wasmtime::Error) -> ModuleFailure {
    if error.downcast_ref::<wasmtime::Trap>().is_some() {
        ModuleFailure::Trapped
    } else {
        ModuleFailure::Wasmtime(error)
    }
}

impl ModuleHost {
    fn open(path: &Path) -> Result<Self> {
        let engine = Engine::default();
        let module = Module::from_file(&engine, path)
            .map_err(|error| anyhow!("loading the prep module {}: {error}", path.display()))?;
        // The version response is unchanged across these ABIs and must be
        // read before selecting any other request or response layout.
        let version = match ModuleInstance::new(&engine, &module)?.invoke(Function::Version, &[])? {
            Abi3Response::Version(version) => version,
            _ => bail!("the module did not answer the version request"),
        };
        Ok(Self {
            engine,
            module,
            version,
        })
    }

    fn prepare(
        &self,
        raw: &InputFile,
        jpegs: &[&InputFile],
        prior_version: u32,
        seed: [u8; 32],
    ) -> Result<PrepareResponse, ModuleFailure> {
        let mut instance = ModuleInstance::new(&self.engine, &self.module)?;
        let prior = PriorTransformSpec::CameraMatrices {
            version: prior_version,
        };
        let params = PrepParams::default();
        if self.version.module_abi_version < 5 {
            let request = PrepareRequest {
                raw: raw.read_bytes()?,
                jpegs: jpegs
                    .iter()
                    .map(|jpeg| jpeg.read_bytes())
                    .collect::<Result<_, _>>()?,
                prior,
                seed,
                params,
            };
            if self.version.module_abi_version == 3 {
                return match instance.request(Function::Prepare, request)? {
                    Abi3Response::Prepare(response) => Ok(response.into()),
                    _ => Err(ModuleFailure::Protocol(
                        "unexpected ABI 3 reply to Prepare".to_owned(),
                    )),
                };
            }
            return match instance.request(Function::Prepare, request)? {
                Response::Prepare(response) => Ok(response),
                _ => Err(ModuleFailure::Protocol(
                    "unexpected reply to Prepare".to_owned(),
                )),
            };
        }
        let members = u32::try_from(jpegs.len())
            .map_err(|_| ModuleFailure::Protocol("too many JPEGs".to_owned()))?;
        instance.stage(
            Function::BeginPrepare,
            BeginPrepareRequest {
                raw: raw.read_bytes()?,
                first_jpeg: jpegs[0].read_bytes()?,
                prior,
                seed,
                params,
                members,
            },
        )?;
        for jpeg in &jpegs[1..] {
            instance.stage(
                Function::ObserveJpeg,
                ObserveJpegRequest {
                    jpeg: jpeg.read_bytes()?,
                },
            )?;
        }
        instance.stage(Function::FinishPrepare, FinishPrepareRequest)?;
        let mut images = Vec::with_capacity(jpegs.len());
        for (index, jpeg) in jpegs.iter().enumerate() {
            match instance.request(
                Function::SampleJpeg,
                SampleJpegRequest {
                    index: index as u32,
                    jpeg: jpeg.read_bytes()?,
                },
            )? {
                Response::SampleJpeg(image) => images.push(image),
                _ => {
                    return Err(ModuleFailure::Protocol(
                        "unexpected reply to SampleJpeg".to_owned(),
                    ));
                }
            }
        }
        Ok(PrepareResponse { images })
    }

    fn build_manifest(
        &self,
        request: &BuildManifestRequest,
    ) -> Result<BuildManifestResponse, ModuleFailure> {
        let mut instance = ModuleInstance::new(&self.engine, &self.module)?;
        if self.version.module_abi_version == 3 {
            let request = Abi3BuildManifestRequest::try_from(request)?;
            return match instance.request(Function::BuildManifest, request)? {
                Abi3Response::BuildManifest(response) => Ok(response.into()),
                _ => Err(ModuleFailure::Protocol(
                    "unexpected ABI 3 reply to BuildManifest".to_owned(),
                )),
            };
        }
        match instance.request(Function::BuildManifest, request)? {
            Response::BuildManifest(response) => Ok(response),
            other => Err(ModuleFailure::Protocol(format!(
                "the module answered a manifest request with {other:?}"
            ))),
        }
    }
}

impl ModuleInstance {
    /// A fresh instance per complete re-render group (or standalone operation).
    fn new(engine: &Engine, module: &Module) -> Result<Self, ModuleFailure> {
        let mut store = Store::new(engine, ());
        let instance = Instance::new(&mut store, module, &[]).map_err(wasm_failure)?;
        let memory = instance.get_memory(&mut store, "memory").ok_or_else(|| {
            ModuleFailure::Protocol("the prep module exports no memory".to_owned())
        })?;
        let alloc = instance
            .get_typed_func::<u32, u32>(&mut store, "ll_alloc")
            .map_err(wasm_failure)?;
        let free = instance
            .get_typed_func::<(u32, u32), ()>(&mut store, "ll_free")
            .map_err(wasm_failure)?;
        let call = instance
            .get_typed_func::<(u32, u32, u32), u64>(&mut store, "ll_call")
            .map_err(wasm_failure)?;
        Ok(ModuleInstance {
            store,
            memory,
            alloc,
            free,
            call,
        })
    }

    fn request<T: Serialize, R: serde::de::DeserializeOwned>(
        &mut self,
        function: Function,
        request: T,
    ) -> Result<R, ModuleFailure> {
        let input = postcard::to_allocvec(&request)
            .map_err(|error| ModuleFailure::Protocol(error.to_string()))?;
        drop(request);
        self.invoke(function, &input)
    }

    fn stage<T: serde::Serialize>(
        &mut self,
        function: Function,
        request: T,
    ) -> Result<(), ModuleFailure> {
        Self::expect_stage(function, self.request(function, request)?)
    }

    fn expect_stage(function: Function, response: Response) -> Result<(), ModuleFailure> {
        match response {
            Response::PrepareStage => Ok(()),
            Response::AlignmentRejected { .. } => Err(ModuleFailure::Protocol(format!(
                "an expected JPEG was rejected for alignment during {function:?}"
            ))),
            _ => Err(ModuleFailure::Protocol(format!(
                "unexpected reply to {function:?}"
            ))),
        }
    }

    fn invoke<R: serde::de::DeserializeOwned>(
        &mut self,
        function: Function,
        input: &[u8],
    ) -> Result<R, ModuleFailure> {
        let len = u32::try_from(input.len())
            .map_err(|_| ModuleFailure::Protocol("the request exceeds 4 GiB".to_owned()))?;
        let in_ptr = self
            .alloc
            .call(&mut self.store, len)
            .map_err(wasm_failure)?;
        self.memory
            .write(&mut self.store, in_ptr as usize, input)
            .map_err(|error| ModuleFailure::Protocol(error.to_string()))?;
        let packed = self
            .call
            .call(&mut self.store, (function.id(), in_ptr, len))
            .map_err(wasm_failure)?;
        self.free
            .call(&mut self.store, (in_ptr, len))
            .map_err(wasm_failure)?;
        let out_ptr = (packed >> 32) as u32;
        let out_len = (packed & u64::from(u32::MAX)) as u32;
        let mut output = vec![0u8; out_len as usize];
        self.memory
            .read(&self.store, out_ptr as usize, &mut output)
            .map_err(|error| ModuleFailure::Protocol(error.to_string()))?;
        self.free
            .call(&mut self.store, (out_ptr, out_len))
            .map_err(wasm_failure)?;

        decode_module_response(&output)
    }
}

fn decode_module_response<R: serde::de::DeserializeOwned>(
    output: &[u8],
) -> Result<R, ModuleFailure> {
    let (result, rest) = postcard::take_from_bytes::<Result<R, ModuleError>>(output)
        .map_err(|error| ModuleFailure::Protocol(error.to_string()))?;
    if !rest.is_empty() {
        return Err(ModuleFailure::Protocol(format!(
            "the module's response has {} trailing bytes",
            rest.len()
        )));
    }
    result.map_err(ModuleFailure::Reported)
}

#[cfg(test)]
#[path = "verify_payload_abi3_tests.rs"]
mod abi3_tests;

struct Group {
    raw: InputFile,
    jpegs: Vec<InputFile>,
}

impl Group {
    fn files(&self) -> impl Iterator<Item = &InputFile> {
        std::iter::once(&self.raw).chain(&self.jpegs)
    }

    /// Legacy records replay all supplied JPEGs. Explicit membership uses only
    /// uniquely named files in this supplied RAW group, in the recorded order.
    fn replay_jpegs(
        &self,
        accepted: Option<&[LocalImageKey]>,
        supplied_names: &BTreeMap<&str, usize>,
    ) -> Result<Vec<&InputFile>> {
        let Some(accepted) = accepted else {
            return Ok(self.jpegs.iter().collect());
        };
        if supplied_names.get(self.raw.name.trim()) != Some(&1) {
            bail!("the recorded RAW name is ambiguous among the supplied files");
        }
        let mut seen = BTreeSet::new();
        let mut jpegs = Vec::with_capacity(accepted.len());
        for key in accepted {
            if !seen.insert(key) {
                bail!("the seed file records duplicate accepted JPEGs");
            }
            if supplied_names.get(key.as_str()) != Some(&1) {
                bail!("a recorded JPEG is missing or ambiguous among the supplied files");
            }
            let jpeg = self
                .jpegs
                .iter()
                .find(|jpeg| jpeg.name.trim() == key.as_str())
                .context("a recorded JPEG does not belong to its supplied RAW group")?;
            jpegs.push(jpeg);
        }
        if jpegs.is_empty() {
            bail!("the seed file records no accepted JPEGs");
        }
        Ok(jpegs)
    }
}

#[cfg(test)]
mod replay_membership_tests {
    use super::*;

    fn input(name: &str) -> InputFile {
        InputFile {
            name: name.to_owned(),
            path: PathBuf::from(name),
            parsed: None,
        }
    }

    fn group(raw: &str, jpegs: &[&str]) -> Group {
        Group {
            raw: input(raw),
            jpegs: jpegs.iter().map(|name| input(name)).collect(),
        }
    }

    fn supplied_names(groups: &[Group]) -> BTreeMap<&str, usize> {
        let mut names = BTreeMap::new();
        for file in groups.iter().flat_map(Group::files) {
            *names.entry(file.name.trim()).or_insert(0) += 1;
        }
        names
    }

    fn keys(names: &[&str]) -> Vec<LocalImageKey> {
        names
            .iter()
            .map(|name| LocalImageKey::new(name).unwrap())
            .collect()
    }

    #[test]
    fn replay_uses_exact_recorded_subset_and_order() {
        let groups = [group("A.RAF", &["A.JPG", "B.JPG", "C.JPG"])];
        let names = supplied_names(&groups);
        let legacy = groups[0].replay_jpegs(None, &names).unwrap();
        assert_eq!(
            legacy
                .iter()
                .map(|file| file.name.as_str())
                .collect::<Vec<_>>(),
            ["A.JPG", "B.JPG", "C.JPG"]
        );
        let exact = groups[0]
            .replay_jpegs(Some(&keys(&["C.JPG", "B.JPG"])), &names)
            .unwrap();
        assert_eq!(
            exact
                .iter()
                .map(|file| file.name.as_str())
                .collect::<Vec<_>>(),
            ["C.JPG", "B.JPG"]
        );
    }

    #[test]
    fn replay_rejects_missing_duplicate_or_mispaired_members() {
        let groups = [
            group("A.RAF", &["A.JPG", "D.JPG", "D.JPG"]),
            group("B.RAF", &["B.JPG"]),
        ];
        let names = supplied_names(&groups);
        for members in [
            &["missing.JPG"][..],
            &["D.JPG"][..],
            &["A.JPG", "A.JPG"][..],
            &["B.JPG"][..],
            &[][..],
        ] {
            assert!(
                groups[0]
                    .replay_jpegs(Some(&keys(members)), &names)
                    .is_err()
            );
        }
        let groups = [group("A.RAF", &["A.JPG"]), group("B.RAF", &["A.JPG"])];
        assert!(
            groups[0]
                .replay_jpegs(Some(&keys(&["A.JPG"])), &supplied_names(&groups))
                .is_err()
        );
        let groups = [group("A.RAF", &["A.JPG"]), group("A.RAF", &["B.JPG"])];
        assert!(
            groups[0]
                .replay_jpegs(Some(&keys(&["A.JPG"])), &supplied_names(&groups))
                .is_err()
        );
    }

    #[test]
    fn exact_replay_fails_on_alignment_rejection() {
        // ABI 5 success uses the same Result and Response tags in ABI 6.
        let success = decode_module_response::<Response>(&[0, 7]).unwrap();
        ModuleInstance::expect_stage(Function::ObserveJpeg, success).unwrap();
        let rejection = postcard::to_allocvec(&Ok::<_, ModuleError>(Response::AlignmentRejected {
            message: "no overlap".to_owned(),
        }))
        .unwrap();
        assert!(
            ModuleInstance::expect_stage(
                Function::ObserveJpeg,
                decode_module_response(&rejection).unwrap()
            )
            .is_err()
        );
    }
}

struct InputFile {
    name: String,
    path: PathBuf,
    parsed: Option<ParsedMetadata>,
}

impl InputFile {
    fn load(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let parsed = looklab_meta::parse(&bytes).ok();
        Ok(Self {
            name: file_name(path),
            path: path.to_path_buf(),
            parsed,
        })
    }

    fn read_bytes(&self) -> Result<Vec<u8>, ModuleFailure> {
        std::fs::read(&self.path).map_err(|error| {
            ModuleFailure::Protocol(format!("reading {}: {error}", self.path.display()))
        })
    }

    fn serial(&self) -> Option<&RawSerial> {
        self.parsed.as_ref().and_then(ParsedMetadata::body_serial)
    }
}

fn load_groups(files: &[PathBuf]) -> Result<Vec<Group>> {
    let mut groups: Vec<Group> = Vec::new();
    for path in files {
        match file_kind(path)? {
            FileKind::Raw => groups.push(Group {
                raw: InputFile::load(path)?,
                jpegs: Vec::new(),
            }),
            FileKind::Jpeg => {
                let Some(group) = groups.last_mut() else {
                    bail!(
                        "{} is a JPEG before any RAW; give each group's RAW first",
                        path.display()
                    );
                };
                group.jpegs.push(InputFile::load(path)?);
            }
        }
    }
    if groups.is_empty() {
        bail!("no RAW file was given");
    }
    for group in &mut groups {
        if group.jpegs.is_empty() {
            bail!("{} has no JPEG in its group", group.raw.name);
        }
        // The site pairs a RAW's JPEGs by file name; prep samples the first as the reference.
        group
            .jpegs
            .sort_by(|left, right| left.name.trim().cmp(right.name.trim()));
    }
    Ok(groups)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Raw,
    Jpeg,
}

fn file_kind(path: &Path) -> Result<FileKind> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    if RawFormat::from_extension(extension).is_some() {
        return Ok(FileKind::Raw);
    }
    if extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg") {
        return Ok(FileKind::Jpeg);
    }
    bail!("{} is not a RAW or JPEG file name", path.display());
}

/// How far a bodyless request's signed time may be from the HAR's own
/// `startedDateTime`. Both come from the contributor's device, so this only
/// allows for the moment between recording the request and signing it.
const MAX_HAR_TIME_SKEW_SECONDS: i64 = 5;

/// The only X-Looklab-Time spelling a signature may cover: canonical decimal.
fn canonical_unix_time(value: &str) -> Option<i64> {
    let time = value.parse::<i64>().ok()?;
    (time >= 0 && time.to_string() == value).then_some(time)
}

/// Parses a HAR `startedDateTime` (ISO 8601 with `Z` or a numeric offset) into
/// Unix seconds, rejecting malformed dates and times.
fn parse_har_time(value: &str) -> Option<i64> {
    let (date, rest) = value.split_once('T')?;
    if date.len() != 10
        || !date.bytes().enumerate().all(|(index, byte)| {
            if index == 4 || index == 7 {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
    {
        return None;
    }
    let mut fields = date.split('-');
    let year: i64 = fields.next()?.parse().ok()?;
    let month: i64 = fields.next()?.parse().ok()?;
    let day: i64 = fields.next()?.parse().ok()?;
    if fields.next().is_some()
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
    {
        return None;
    }
    let (clock, offset) = match rest.strip_suffix('Z') {
        Some(clock) => (clock, 0),
        None => {
            let index = rest.rfind(['+', '-'])?;
            let (clock, zone) = rest.split_at(index);
            let sign = if zone.starts_with('+') { 1 } else { -1 };
            let (hours, minutes) = zone[1..].split_once(':')?;
            let hours: i64 = hours.parse().ok()?;
            let minutes: i64 = minutes.parse().ok()?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            (clock, sign * (hours * 3600 + minutes * 60))
        }
    };
    let (clock, fraction) = clock.split_once('.').unwrap_or((clock, ""));
    if clock.len() != 8
        || !clock.bytes().enumerate().all(|(index, byte)| {
            if index == 2 || index == 5 {
                byte == b':'
            } else {
                byte.is_ascii_digit()
            }
        })
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let mut fields = clock.split(':');
    let hours: i64 = fields.next()?.parse().ok()?;
    let minutes: i64 = fields.next()?.parse().ok()?;
    let seconds: i64 = fields.next()?.parse().ok()?;
    if fields.next().is_some() || hours > 23 || minutes > 59 || seconds > 59 {
        return None;
    }
    Some(
        days_from_civil(year, month, day) * 86_400 + hours * 3600 + minutes * 60 + seconds - offset,
    )
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[derive(Debug, Deserialize)]
struct Har {
    log: HarLog,
}

#[derive(Debug, Deserialize)]
struct HarLog {
    entries: Vec<HarEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HarEntry {
    /// The browser's wall-clock time when it started the request.
    started_date_time: Option<String>,
    request: HarRequest,
    response: Option<HarResponse>,
}

#[derive(Debug, Deserialize)]
struct HarResponse {
    // Playwright records aborted fetches with status -1 rather than an HTTP code.
    status: Option<i32>,
    content: HarResponseContent,
}

#[derive(Debug, Deserialize)]
struct HarResponseContent {
    text: Option<String>,
    encoding: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HarRequest {
    method: String,
    url: String,
    #[serde(default)]
    headers: Vec<HarHeader>,
    #[serde(default)]
    post_data: Option<HarPostData>,
}

#[derive(Debug, Deserialize)]
struct HarHeader {
    name: String,
    value: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HarPostData {
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    encoding: Option<String>,
}

impl Har {
    fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }
}

impl HarRequest {
    /// The bytes sent: base64 when the exporter says so, otherwise the text itself.
    fn body(&self) -> Result<Vec<u8>> {
        let Some(post) = self.post_data.as_ref() else {
            return Ok(Vec::new());
        };
        let Some(text) = post.text.as_deref() else {
            return Ok(Vec::new());
        };
        match post.encoding.as_deref() {
            Some("base64") => decode_base64(text),
            Some(other) => bail!("the recorded body uses the unsupported HAR encoding {other:?}"),
            None => Ok(text.as_bytes().to_vec()),
        }
    }
}

fn decode_base64(text: &str) -> Result<Vec<u8>> {
    let text = text.trim();
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(text))
        .context("the recorded body is not base64")
}

/// A request header outside this list can carry data off the site.
fn is_browser_header(name: &str) -> bool {
    const ALLOWED: &[&str] = &[
        "accept",
        "accept-encoding",
        "accept-language",
        "cache-control",
        "connection",
        "content-length",
        "content-type",
        "cookie",
        "dnt",
        "expect",
        "host",
        "if-match",
        "if-modified-since",
        "if-none-match",
        "if-range",
        "if-unmodified-since",
        "origin",
        "pragma",
        "priority",
        "range",
        "referer",
        "te",
        "upgrade-insecure-requests",
        "user-agent",
    ];
    let name = name.to_ascii_lowercase();
    name.starts_with("sec-") || ALLOWED.contains(&name.as_str())
}

fn audit_request(
    request: &HarRequest,
    started: Option<&str>,
    class: RequestClass,
    service: &Service<'_>,
    auth: &mut AuthExpectation,
    session: Option<SessionPublicKey>,
    findings: &mut Findings,
) {
    for header in &request.headers {
        let name = header.name.to_ascii_lowercase();
        let pinned = (name == "authorization" && class.carries_session_token())
            || ((name == "x-looklab-signature" || name == "x-looklab-time")
                && class.signs_header());
        if !pinned && !is_browser_header(&header.name) {
            findings.review(format!(
                "request {} {} carries header {:?}: {:?}",
                request.method, request.url, header.name, header.value
            ));
        }
    }
    if class.carries_session_token() {
        audit_authorization(request, class, auth, findings);
    }
    if class.signs_header() {
        audit_header_signature(request, started, class, session, findings);
    }
    match class {
        RequestClass::Nonce
        | RequestClass::BodyDraft
        | RequestClass::SessionRead
        | RequestClass::SessionStatus
        | RequestClass::SendStatus
        | RequestClass::SessionRevoke
        | RequestClass::ModQueue
        | RequestClass::ModCredentialReview
        | RequestClass::ModProposal => audit_bodyless(request, findings),
        RequestClass::Session => audit_sign_in(request, service, findings),
        RequestClass::Withdraw => {
            audit_contribution_action(request, RequestDomain::Withdraw, session, findings)
        }
        RequestClass::RenewSettingsRetention => audit_contribution_action(
            request,
            RequestDomain::RenewSettingsRetention,
            session,
            findings,
        ),
        RequestClass::ModDecision
        | RequestClass::ModLook
        | RequestClass::ModBlock
        | RequestClass::ModCredentialEvidence
        | RequestClass::ModMessage => audit_json_action(request, class, session, findings),
        RequestClass::RegisterStart => {
            audit_registration(request, &["display_handle"], findings);
        }
        RequestClass::RegisterFinish => {
            audit_registration(request, &["handle", "credential"], findings);
        }
        RequestClass::ManualWithdrawal => audit_withdrawal(request, service, session, findings),
        RequestClass::ManualModeration => {
            audit_manual_moderation(request, service, session, findings)
        }
        RequestClass::ManualSummary => audit_manual_summary(request, service, findings),
        RequestClass::Upload | RequestClass::ManualConfirmation | RequestClass::Unexpected => {}
    }
}

fn audit_authorization(
    request: &HarRequest,
    class: RequestClass,
    auth: &mut AuthExpectation,
    findings: &mut Findings,
) {
    let mut headers = request
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("authorization"));
    let Some(header) = headers.next() else {
        if class == RequestClass::Upload
            && let Ok(body) = request.body()
            && peek_version(&body) == Some(VERSION_V4)
        {
            findings.note("  v4 upload: superseded protocol, no session token");
            return;
        }
        findings.fail(format!(
            "request {} {} carries no Authorization: Bearer token",
            request.method, request.url
        ));
        return;
    };
    if headers.next().is_some() {
        findings.fail(format!(
            "request {} {} carries more than one Authorization header",
            request.method, request.url
        ));
        return;
    }
    let Some(value) = header.value.strip_prefix("Bearer ") else {
        findings.fail(format!(
            "request {} {} Authorization is not a Bearer token",
            request.method, request.url
        ));
        return;
    };
    let Some(token) = StatusToken::from_base64url(value) else {
        findings.fail(format!(
            "request {} {} carries a Bearer token that is not 43 base64url characters decoding to 32 bytes",
            request.method, request.url
        ));
        return;
    };
    findings.session_token = true;
    let token = token.as_str();
    if let Some(expected) = &auth.expected {
        if token != expected {
            findings.fail(format!(
                "request {} {} carries a session token other than the one recorded at sign-in",
                request.method, request.url
            ));
        }
    } else if let Some(pinned) = &auth.pinned_hash {
        if &hex(&sha256(token.as_bytes())) != pinned {
            findings.fail(format!(
                "request {} {} carries a session token whose SHA-256 differs from the value pinned in the state file",
                request.method, request.url
            ));
        }
    } else {
        match &auth.seen {
            None => {
                if !auth.pinned_reviewed {
                    findings.review(format!(
                        "the session token first seen at {} {} has no recorded issue and no pinned hash; review it and pin it by running again",
                        request.method, request.url
                    ));
                    auth.pinned_reviewed = true;
                }
                auth.seen = Some(token.to_owned());
            }
            Some(seen) if seen == token => {}
            Some(_) => findings.fail(format!(
                "request {} {} carries a session token other than the first token in the HAR",
                request.method, request.url
            )),
        }
    }
}

fn audit_header_signature(
    request: &HarRequest,
    started: Option<&str>,
    class: RequestClass,
    session: Option<SessionPublicKey>,
    findings: &mut Findings,
) {
    let mut headers = request
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("x-looklab-signature"));
    let Some(header) = headers.next() else {
        findings.fail(format!(
            "request {} {} carries no X-Looklab-Signature header",
            request.method, request.url
        ));
        return;
    };
    if headers.next().is_some() {
        findings.fail(format!(
            "request {} {} carries more than one X-Looklab-Signature header",
            request.method, request.url
        ));
        return;
    }
    let Some(signature) = SessionSignature::from_base64url(&header.value) else {
        findings.fail(format!(
            "request {} {} X-Looklab-Signature is not 64 base64url bytes",
            request.method, request.url
        ));
        return;
    };
    let Some(time) = request
        .headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case("x-looklab-time"))
        .map(|header| header.value.clone())
    else {
        findings.fail(format!(
            "request {} {} carries no X-Looklab-Time header",
            request.method, request.url
        ));
        return;
    };
    let Some(signed_time) = canonical_unix_time(&time) else {
        findings.fail(format!(
            "request {} {} X-Looklab-Time is not the canonical decimal Unix time",
            request.method, request.url
        ));
        return;
    };
    let Some(started) = started else {
        findings.fail(format!(
            "request {} {} has no startedDateTime to compare its signed time with",
            request.method, request.url
        ));
        return;
    };
    let Some(started_time) = parse_har_time(started) else {
        findings.fail(format!(
            "request {} {} startedDateTime {started:?} is not an ISO 8601 UTC time",
            request.method, request.url
        ));
        return;
    };
    if signed_time.abs_diff(started_time) > MAX_HAR_TIME_SKEW_SECONDS.unsigned_abs() {
        findings.fail(format!(
            "request {} {} signs time {signed_time}, which is more than {MAX_HAR_TIME_SKEW_SECONDS} s from its HAR startedDateTime {started}",
            request.method, request.url
        ));
        return;
    }
    let Some(path) = UrlParts::parse(&request.url).map(|parts| parts.path().to_owned()) else {
        findings.fail(format!("request {} is not a URL", request.url));
        return;
    };
    let Some(domain) = class.header_domain(&path) else {
        return;
    };
    let digest = request_digest(
        domain,
        &looklab_upload::bind(&[request.method.as_bytes(), path.as_bytes(), time.as_bytes()]),
    );
    let what = format!(
        "request {} {} header signature",
        request.method, request.url
    );
    match session {
        Some(key) => {
            verify_session_value(digest.as_bytes(), key, &signature, &what, findings);
        }
        None => findings.review(format!(
            "{what}: no certified session key is recorded, so the signature is only shape-checked"
        )),
    }
}

fn audit_bodyless(request: &HarRequest, findings: &mut Findings) {
    match request.body() {
        Ok(body) if body.is_empty() => {}
        Ok(body) => findings.fail(format!(
            "request {} {} carries a body, but this endpoint takes none: {:?}",
            request.method,
            request.url,
            String::from_utf8_lossy(&body)
        )),
        Err(error) => findings.fail(format!(
            "request {} {} body: {error}",
            request.method, request.url
        )),
    }
}

fn audit_nonce_and_signature(
    object: &serde_json::Map<String, serde_json::Value>,
    request: &HarRequest,
    findings: &mut Findings,
) {
    let Some(nonce) = object.get("nonce").and_then(serde_json::Value::as_str) else {
        findings.fail(format!(
            "request {} {} body has no nonce",
            request.method, request.url
        ));
        return;
    };
    match decode_url_field(nonce)
        .ok()
        .and_then(|bytes| Nonce::from_slice(&bytes))
    {
        Some(_) => {}
        None => findings.fail(format!(
            "request {} {} body's nonce is not a 32-byte base64url value",
            request.method, request.url
        )),
    }
    let Some(signature) = object
        .get("session_signature")
        .and_then(serde_json::Value::as_str)
    else {
        findings.fail(format!(
            "request {} {} body has no session_signature",
            request.method, request.url
        ));
        return;
    };
    if SessionSignature::from_base64url(signature).is_none() {
        findings.fail(format!(
            "request {} {} body's session_signature is not 64 base64url bytes",
            request.method, request.url
        ));
    }
}

fn audit_json_action(
    request: &HarRequest,
    class: RequestClass,
    session: Option<SessionPublicKey>,
    findings: &mut Findings,
) {
    let body = match request.body() {
        Ok(body) => body,
        Err(error) => {
            findings.fail(format!(
                "request {} {} body: {error}",
                request.method, request.url
            ));
            return;
        }
    };
    let value: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            findings.fail(format!(
                "request {} {} body is not JSON: {error}",
                request.method, request.url
            ));
            return;
        }
    };
    let Some(object) = value.as_object() else {
        findings.fail(format!(
            "request {} {} body is not a JSON object",
            request.method, request.url
        ));
        return;
    };
    let allowed: &[&str] = match class {
        RequestClass::ModDecision => &[
            "nonce",
            "session_signature",
            "proposal_id",
            "decision",
            "reason",
            "correction",
        ],
        RequestClass::ModBlock => &["nonce", "session_signature", "credential", "reason"],
        RequestClass::ModCredentialEvidence => &[
            "nonce",
            "session_signature",
            "credential",
            "action",
            "reason",
        ],
        RequestClass::ModMessage => &["nonce", "session_signature", "proposal_id", "body"],
        RequestClass::ModLook => {
            let Some(parts) = UrlParts::parse(&request.url) else {
                findings.fail(format!("request {} is not a URL", request.url));
                return;
            };
            match parts.path().rsplit('/').next().unwrap_or_default() {
                "hide" | "remove" | "relist" => &["nonce", "session_signature", "look", "reason"],
                "revert" => &[
                    "nonce",
                    "session_signature",
                    "look",
                    "reason",
                    "target_version",
                    "rejected_contributions",
                ],
                "reanchor" => &["nonce", "session_signature", "look", "reason", "version"],
                action => {
                    findings.fail(format!(
                        "request {} {} moderation action {action:?} is not known",
                        request.method, request.url
                    ));
                    return;
                }
            }
        }
        _ => &[],
    };
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            findings.fail(format!(
                "request {} {} body carries an unaccounted key {key:?}",
                request.method, request.url
            ));
        }
    }
    audit_nonce_and_signature(object, request, findings);
    let Some(domain) = class.action_domain() else {
        return;
    };
    let payload = match moderation_payload(request, class, object, findings) {
        Some(payload) => payload,
        None => return,
    };
    let Some(nonce) = object
        .get("nonce")
        .and_then(serde_json::Value::as_str)
        .and_then(|nonce| decode_url_field(nonce).ok())
        .and_then(|bytes| Nonce::from_slice(&bytes))
    else {
        return;
    };
    let Some(signature) = object
        .get("session_signature")
        .and_then(serde_json::Value::as_str)
        .and_then(SessionSignature::from_base64url)
    else {
        return;
    };
    let challenge = Challenge::new(&nonce, &request_digest(domain, &payload));
    let what = format!(
        "request {} {} session signature",
        request.method, request.url
    );
    match session {
        Some(key) => {
            verify_session_signature(challenge, key, &signature, &what, findings);
        }
        None => findings.review(format!(
            "{what}: no certified session key is recorded, so the signature is only shape-checked"
        )),
    }
}

fn required_string(
    object: &serde_json::Map<String, serde_json::Value>,
    request: &HarRequest,
    key: &str,
    findings: &mut Findings,
) -> Option<String> {
    match object.get(key) {
        Some(serde_json::Value::String(value)) => Some(value.clone()),
        Some(_) => {
            findings.fail(format!(
                "request {} {} body field {key} is not a string",
                request.method, request.url
            ));
            None
        }
        None => {
            findings.fail(format!(
                "request {} {} body has no {key}",
                request.method, request.url
            ));
            None
        }
    }
}

fn required_u64(
    object: &serde_json::Map<String, serde_json::Value>,
    request: &HarRequest,
    key: &str,
    findings: &mut Findings,
) -> Option<u64> {
    match object.get(key) {
        Some(value) => match value.as_u64() {
            Some(number) => Some(number),
            None => {
                findings.fail(format!(
                    "request {} {} body field {key} is not an unsigned integer",
                    request.method, request.url
                ));
                None
            }
        },
        None => {
            findings.fail(format!(
                "request {} {} body has no {key}",
                request.method, request.url
            ));
            None
        }
    }
}

/// The `bind([...])` payload each moderation route signs, with the same fields
/// and order the server uses.
fn moderation_payload(
    request: &HarRequest,
    class: RequestClass,
    object: &serde_json::Map<String, serde_json::Value>,
    findings: &mut Findings,
) -> Option<Vec<u8>> {
    let parts: Vec<Vec<u8>> = match class {
        RequestClass::ModDecision => {
            let decision = required_string(object, request, "decision", findings)?;
            if !matches!(decision.as_str(), "approve" | "reject" | "request_info") {
                findings.fail(format!(
                    "request {} {} decision is not a known value: {decision:?}",
                    request.method, request.url
                ));
                return None;
            }
            let mut parts = vec![
                required_string(object, request, "proposal_id", findings)?.into_bytes(),
                decision.into_bytes(),
                required_string(object, request, "reason", findings)?.into_bytes(),
            ];
            if object
                .get("correction")
                .is_some_and(|value| !value.is_null())
            {
                parts.push(required_string(object, request, "correction", findings)?.into_bytes());
            }
            parts
        }
        RequestClass::ModBlock => vec![
            required_string(object, request, "credential", findings)?.into_bytes(),
            required_string(object, request, "reason", findings)?.into_bytes(),
        ],
        RequestClass::ModCredentialEvidence => {
            let credential = required_string(object, request, "credential", findings)?;
            let Ok(id) = looklab_server::CredentialId::try_from(credential) else {
                findings.fail("credential evidence moderation needs a credential UUID");
                return None;
            };
            let action = required_string(object, request, "action", findings)?;
            let Ok(action) = serde_json::from_value::<looklab_publish::CredentialEvidenceAction>(
                serde_json::Value::String(action),
            ) else {
                findings.fail("credential evidence moderation action is not known");
                return None;
            };
            vec![
                id.as_str().as_bytes().to_vec(),
                action.as_str().as_bytes().to_vec(),
                required_string(object, request, "reason", findings)?.into_bytes(),
            ]
        }
        RequestClass::ModMessage => vec![
            required_string(object, request, "proposal_id", findings)?.into_bytes(),
            required_string(object, request, "body", findings)?.into_bytes(),
        ],
        RequestClass::ModLook => {
            let Some(parts) = UrlParts::parse(&request.url) else {
                findings.fail(format!("request {} is not a URL", request.url));
                return None;
            };
            let action = parts
                .path()
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_owned();
            match action.as_str() {
                "hide" | "remove" | "relist" => vec![
                    action.into_bytes(),
                    required_string(object, request, "look", findings)?.into_bytes(),
                    required_string(object, request, "reason", findings)?.into_bytes(),
                ],
                "revert" => {
                    let version = required_u64(object, request, "target_version", findings)?;
                    let mut parts = vec![
                        action.into_bytes(),
                        required_string(object, request, "look", findings)?.into_bytes(),
                        version.to_string().into_bytes(),
                    ];
                    let Some(rejected) = object.get("rejected_contributions") else {
                        findings.fail(format!(
                            "request {} {} body has no rejected_contributions",
                            request.method, request.url
                        ));
                        return None;
                    };
                    let Some(rejected) = rejected.as_array() else {
                        findings.fail(format!(
                            "request {} {} body field rejected_contributions is not an array",
                            request.method, request.url
                        ));
                        return None;
                    };
                    for id in rejected {
                        let Some(id) = id.as_str() else {
                            findings.fail(format!(
                                "request {} {} rejected_contributions holds a non-string id",
                                request.method, request.url
                            ));
                            return None;
                        };
                        parts.push(id.as_bytes().to_vec());
                    }
                    parts.push(required_string(object, request, "reason", findings)?.into_bytes());
                    parts
                }
                "reanchor" => {
                    let version = required_u64(object, request, "version", findings)?;
                    vec![
                        action.into_bytes(),
                        required_string(object, request, "look", findings)?.into_bytes(),
                        version.to_string().into_bytes(),
                        required_string(object, request, "reason", findings)?.into_bytes(),
                    ]
                }
                other => {
                    findings.fail(format!(
                        "request {} {} moderation action {other:?} is not known",
                        request.method, request.url
                    ));
                    return None;
                }
            }
        }
        _ => return None,
    };
    let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
    Some(looklab_upload::bind(&refs))
}

fn audit_contribution_action(
    request: &HarRequest,
    domain: RequestDomain,
    session: Option<SessionPublicKey>,
    findings: &mut Findings,
) {
    let body = match request.body() {
        Ok(body) => body,
        Err(error) => {
            findings.fail(format!(
                "request {} {} body: {error}",
                request.method, request.url
            ));
            return;
        }
    };
    let value: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            findings.fail(format!(
                "request {} {} body is not JSON: {error}",
                request.method, request.url
            ));
            return;
        }
    };
    let Some(object) = value.as_object() else {
        findings.fail(format!(
            "request {} {} body is not a JSON object",
            request.method, request.url
        ));
        return;
    };
    for key in object.keys() {
        if !["nonce", "session_signature", "contribution_ids"].contains(&key.as_str()) {
            findings.fail(format!(
                "request {} {} body carries an unaccounted key {key:?}",
                request.method, request.url
            ));
        }
    }
    audit_nonce_and_signature(object, request, findings);
    let Some(ids) = object
        .get("contribution_ids")
        .and_then(serde_json::Value::as_array)
    else {
        findings.fail(format!(
            "request {} {} body has no contribution_ids array",
            request.method, request.url
        ));
        return;
    };
    if ids.is_empty() {
        findings.fail(format!(
            "request {} {} body's contribution_ids is empty",
            request.method, request.url
        ));
    }
    for id in ids {
        if !id
            .as_str()
            .is_some_and(|text| !text.is_empty() && text.len() <= 128)
        {
            findings.fail(format!(
                "request {} {} body's contribution_ids has a non-string or overlong id",
                request.method, request.url
            ));
        }
    }
    let Some(nonce) = object
        .get("nonce")
        .and_then(serde_json::Value::as_str)
        .and_then(|nonce| decode_url_field(nonce).ok())
        .and_then(|bytes| Nonce::from_slice(&bytes))
    else {
        return;
    };
    let Some(signature) = object
        .get("session_signature")
        .and_then(serde_json::Value::as_str)
        .and_then(SessionSignature::from_base64url)
    else {
        return;
    };
    let mut canonical: Vec<String> = ids
        .iter()
        .filter_map(|id| id.as_str().map(str::to_owned))
        .collect();
    canonical.sort_unstable();
    canonical.dedup();
    let payload = canonical.join("\n");
    let challenge = Challenge::new(&nonce, &request_digest(domain, payload.as_bytes()));
    let what = format!(
        "request {} {} session signature",
        request.method, request.url
    );
    match session {
        Some(key) => {
            verify_session_signature(challenge, key, &signature, &what, findings);
        }
        None => findings.review(format!(
            "{what}: no certified session key is recorded, so the signature is only shape-checked"
        )),
    }
}

fn audit_manual_summary(request: &HarRequest, service: &Service<'_>, findings: &mut Findings) {
    if request.post_data.is_some() {
        findings.fail(format!(
            "request {} {} carries a body, but the camera summary is a GET",
            request.method, request.url
        ));
        return;
    }
    let Some(parts) = UrlParts::parse(&request.url) else {
        return;
    };
    let Some(camera) = manual_summary_camera(parts.path()) else {
        return;
    };
    let Ok(camera_id) = BodyId::new(camera) else {
        findings.fail(format!(
            "the camera summary names an invalid camera {:?}",
            escaped(camera)
        ));
        return;
    };
    let Some(manuals) = service.manuals else {
        findings.fail(
            "the camera summary has no local documented manual catalog to resolve its camera",
        );
        return;
    };
    let Some(catalog_camera) = manuals.camera(&camera_id) else {
        findings.fail(format!(
            "the camera summary names {}, which is not in the local documented manual catalog",
            escaped(camera)
        ));
        return;
    };
    findings.note(format!(
        "  camera summary target: {} ({} {})",
        escaped(catalog_camera.id.as_str()),
        escaped(&catalog_camera.make),
        escaped(&catalog_camera.model)
    ));
}

fn audit_sign_in(request: &HarRequest, service: &Service<'_>, findings: &mut Findings) {
    let body = match request.body() {
        Ok(body) => body,
        Err(error) => {
            findings.fail(format!(
                "request {} {} body: {error}",
                request.method, request.url
            ));
            return;
        }
    };
    let fields = match decode_sign_in(&body) {
        Ok(fields) => fields,
        Err(error) => {
            findings.fail(format!(
                "request {} {}: {error}",
                request.method, request.url
            ));
            return;
        }
    };
    if request
        .headers
        .iter()
        .any(|header| header.name.eq_ignore_ascii_case("authorization"))
    {
        findings.fail(format!(
            "request {} {} mints a session token and must not carry an Authorization header",
            request.method, request.url
        ));
    }
    let sign_in = sign_in_from_fields(fields);
    findings.note(format!(
        "  sign-in: credential {}, session public key {}",
        hex(&sign_in.credential_id),
        sign_in.public_key.to_base64url()
    ));
    check_assertion(
        &sign_in.assertion,
        service,
        sign_in.challenge,
        "H(nonce ‖ H(looklab-request-v1:session:) ‖ session public key)",
        findings,
    );
}

fn decode_url_field(value: &str) -> std::result::Result<Vec<u8>, base64::DecodeError> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(value)
}

fn audit_registration(request: &HarRequest, allowed: &[&str], findings: &mut Findings) {
    let body = match request.body() {
        Ok(body) => body,
        Err(error) => {
            findings.fail(format!(
                "request {} {} body: {error}",
                request.method, request.url
            ));
            return;
        }
    };
    findings.note(format!(
        "  {} {} body: {}",
        request.method,
        request.url,
        String::from_utf8_lossy(&body)
    ));
    if body.is_empty() {
        findings.fail(format!(
            "request {} {} has no JSON body",
            request.method, request.url
        ));
        return;
    }
    let value: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            findings.fail(format!(
                "request {} {} body is not JSON: {error}",
                request.method, request.url
            ));
            return;
        }
    };
    let Some(object) = value.as_object() else {
        findings.fail(format!(
            "request {} {} body is not a JSON object",
            request.method, request.url
        ));
        return;
    };
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            findings.fail(format!(
                "request {} {} body carries an unaccounted key {key:?}",
                request.method, request.url
            ));
        }
    }
    for key in allowed {
        if !object.contains_key(*key) {
            findings.fail(format!("registration body is missing {key:?}"));
        }
    }
    if allowed == ["display_handle"] {
        if !object.get("display_handle").is_some_and(|value| {
            value.is_null()
                || value.as_str().is_some_and(|handle| {
                    !handle.is_empty()
                        && handle.chars().count() <= 64
                        && !handle.chars().any(char::is_control)
                })
        }) {
            findings.fail("registration display_handle must be null or a valid display handle");
        }
        return;
    }
    if !object
        .get("handle")
        .is_some_and(serde_json::Value::is_string)
    {
        findings.fail("registration handle must be a string");
    }
    let Some(credential) = object.get("credential") else {
        return;
    };
    audit_registration_credential(credential, findings);
}

fn audit_registration_credential(credential: &serde_json::Value, findings: &mut Findings) {
    let Some(object) = credential.as_object() else {
        findings.fail("registration credential must be an object");
        return;
    };
    for key in object.keys() {
        if ![
            "id",
            "rawId",
            "type",
            "response",
            "authenticatorAttachment",
            "clientExtensionResults",
        ]
        .contains(&key.as_str())
        {
            findings.fail(format!(
                "registration credential carries an unaccounted key {key:?}"
            ));
        }
    }
    for key in ["id", "rawId"] {
        if !object
            .get(key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| {
                decode_url_field(text).is_ok_and(|bytes| !bytes.is_empty() && bytes.len() <= 255)
            })
        {
            findings.fail(format!(
                "registration credential {key} must be a base64url credential ID"
            ));
        }
    }
    if object.get("id") != object.get("rawId") {
        findings.fail("registration credential id and rawId differ");
    }
    if object.get("type").and_then(serde_json::Value::as_str) != Some("public-key") {
        findings.fail("registration credential type must be public-key");
    }
    if let Some(attachment) = object.get("authenticatorAttachment")
        && !attachment.is_null()
        && !matches!(attachment.as_str(), Some("platform" | "cross-platform"))
    {
        findings.fail("registration authenticatorAttachment is not a WebAuthn attachment");
    }
    match object
        .get("clientExtensionResults")
        .and_then(serde_json::Value::as_object)
    {
        Some(extensions) if extensions.is_empty() => {}
        Some(extensions) => {
            findings.review(format!("registration client extensions: {extensions:?}"))
        }
        None => findings.fail("registration clientExtensionResults must be an object"),
    }
    let Some(response) = object
        .get("response")
        .and_then(serde_json::Value::as_object)
    else {
        findings.fail("registration credential response must be an object");
        return;
    };
    for key in response.keys() {
        if ![
            "clientDataJSON",
            "attestationObject",
            "authenticatorData",
            "publicKey",
            "publicKeyAlgorithm",
            "transports",
        ]
        .contains(&key.as_str())
        {
            findings.fail(format!(
                "registration response carries an unaccounted key {key:?}"
            ));
        }
    }
    for key in [
        "clientDataJSON",
        "attestationObject",
        "authenticatorData",
        "publicKey",
    ] {
        match response.get(key) {
            None if matches!(key, "authenticatorData" | "publicKey") => {}
            Some(value) if key == "publicKey" && value.is_null() => {}
            Some(value)
                if value
                    .as_str()
                    .is_some_and(|text| decode_url_field(text).is_ok()) => {}
            _ => findings.fail(format!("registration response {key} must be base64url")),
        }
    }
    if let Some(algorithm) = response.get("publicKeyAlgorithm")
        && !algorithm.is_i64()
    {
        findings.fail("registration publicKeyAlgorithm must be an integer");
    }
    if let Some(transports) = response.get("transports")
        && !transports.as_array().is_some_and(|values| {
            values.iter().all(|value| {
                matches!(
                    value.as_str(),
                    Some("usb" | "nfc" | "ble" | "internal" | "hybrid" | "smart-card")
                )
            })
        })
    {
        findings.fail("registration transports must contain WebAuthn transports");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestClass {
    Nonce,
    Upload,
    BodyDraft,
    ManualConfirmation,
    ManualWithdrawal,
    ManualModeration,
    ManualSummary,
    Session,
    SessionRead,
    SessionStatus,
    SendStatus,
    SessionRevoke,
    Withdraw,
    RenewSettingsRetention,
    ModQueue,
    ModProposal,
    ModDecision,
    ModLook,
    ModBlock,
    ModCredentialEvidence,
    ModCredentialReview,
    ModMessage,
    RegisterStart,
    RegisterFinish,
    Unexpected,
}

impl RequestClass {
    /// Routes that present the session token in `Authorization`.
    fn carries_session_token(self) -> bool {
        matches!(
            self,
            Self::Upload
                | Self::ManualConfirmation
                | Self::ManualWithdrawal
                | Self::ManualModeration
                | Self::SessionRead
                | Self::SessionStatus
                | Self::SendStatus
                | Self::SessionRevoke
                | Self::Withdraw
                | Self::RenewSettingsRetention
                | Self::ModQueue
                | Self::ModProposal
                | Self::ModDecision
                | Self::ModLook
                | Self::ModBlock
                | Self::ModCredentialEvidence
                | Self::ModCredentialReview
                | Self::ModMessage
        )
    }

    /// The domain a bodyless request signs over.
    fn header_domain(self, path: &str) -> Option<RequestDomain> {
        match self {
            Self::SessionRead => Some(RequestDomain::SessionRead),
            Self::SessionStatus => Some(RequestDomain::ContributionFeed),
            Self::SendStatus => Some(RequestDomain::SendStatus),
            Self::SessionRevoke if path.ends_with("/revoke") => Some(RequestDomain::SessionRevoke),
            Self::SessionRevoke => Some(RequestDomain::SessionRevokeOne),
            Self::ModQueue => Some(RequestDomain::ModQueue),
            Self::ModCredentialReview => Some(RequestDomain::ModCredentialReview),
            Self::ModProposal => Some(RequestDomain::ModProposal),
            _ => None,
        }
    }

    /// The domain a JSON moderation action signs over.
    fn action_domain(self) -> Option<RequestDomain> {
        match self {
            Self::ModDecision => Some(RequestDomain::ModDecision),
            Self::ModLook => Some(RequestDomain::ModLook),
            Self::ModBlock => Some(RequestDomain::ModBlock),
            Self::ModCredentialEvidence => Some(RequestDomain::ModCredentialEvidence),
            Self::ModMessage => Some(RequestDomain::ModMessage),
            _ => None,
        }
    }

    /// Bodyless routes that carry their signature in `X-Looklab-Signature`.
    fn signs_header(self) -> bool {
        matches!(
            self,
            Self::SessionRead
                | Self::SessionStatus
                | Self::SendStatus
                | Self::SessionRevoke
                | Self::ModQueue
                | Self::ModCredentialReview
                | Self::ModProposal
        )
    }
}

fn classify(request: &HarRequest, origin: &Origin) -> RequestClass {
    let Some(parts) = UrlParts::parse(&request.url) else {
        return RequestClass::Unexpected;
    };
    if parts.origin() != origin.0 {
        return RequestClass::Unexpected;
    }
    if parts.path_and_query != parts.path() {
        return RequestClass::Unexpected;
    }
    match (request.method.as_str(), parts.path()) {
        ("POST", NONCE_PATH) => RequestClass::Nonce,
        ("POST", UPLOAD_PATH) => RequestClass::Upload,
        ("POST", MANUAL_CONFIRMATION_PATH) => RequestClass::ManualConfirmation,
        ("POST", MANUAL_WITHDRAWAL_PATH) => RequestClass::ManualWithdrawal,
        ("POST", SESSION_PATH) => RequestClass::Session,
        ("GET", SESSION_PATH) => RequestClass::SessionRead,
        ("GET", SESSION_STATUS_PATH) => RequestClass::SessionStatus,
        ("GET", path) if send_status_path(path).is_some() => RequestClass::SendStatus,
        ("POST", SESSION_REVOKE_PATH) => RequestClass::SessionRevoke,
        ("DELETE", SESSION_PATH) => RequestClass::SessionRevoke,
        ("POST", WITHDRAW_PATH) => RequestClass::Withdraw,
        ("POST", "/api/contributions/renew") => RequestClass::RenewSettingsRetention,
        ("GET", path)
            if path
                .strip_prefix("/api/body-draft/")
                .is_some_and(|id| BodyId::new(id).is_ok()) =>
        {
            RequestClass::BodyDraft
        }
        ("GET", MOD_QUEUE_PATH) => RequestClass::ModQueue,
        ("GET", path) if mod_credential_id(path).is_some() => RequestClass::ModCredentialReview,
        ("GET", path) if mod_proposal_id(path).is_some() => RequestClass::ModProposal,
        ("POST", MOD_DECISION_PATH) => RequestClass::ModDecision,
        ("POST", path) if mod_look_action(path).is_some() => RequestClass::ModLook,
        ("POST", MOD_BLOCK_PATH) => RequestClass::ModBlock,
        ("POST", MOD_CREDENTIAL_EVIDENCE_PATH) => RequestClass::ModCredentialEvidence,
        ("POST", MOD_MESSAGE_PATH) => RequestClass::ModMessage,
        ("POST", REGISTER_START_PATH) => RequestClass::RegisterStart,
        ("POST", REGISTER_FINISH_PATH) => RequestClass::RegisterFinish,
        ("GET", path) if manual_summary_camera(path).is_some() => RequestClass::ManualSummary,
        ("POST", path) if manual_moderation_path(path).is_some() => RequestClass::ManualModeration,
        _ => RequestClass::Unexpected,
    }
}

fn send_status_path(path: &str) -> Option<([u8; 32], [u8; 32])> {
    fn digest(text: &str) -> Option<[u8; 32]> {
        if text.len() != 64
            || !text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return None;
        }
        let mut result = [0; 32];
        for (index, byte) in result.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
        }
        Some(result)
    }
    let (nonce, manifest) = path.strip_prefix("/api/send-status/")?.split_once('/')?;
    Some((digest(nonce)?, digest(manifest)?))
}

fn manual_summary_camera(path: &str) -> Option<&str> {
    let camera = path.strip_prefix(MANUAL_SUMMARY_PREFIX)?;
    let (make, model) = camera.split_once('/')?;
    (!make.is_empty() && !model.is_empty() && !model.contains('/')).then_some(camera)
}

fn mod_credential_id(path: &str) -> Option<looklab_server::CredentialId> {
    looklab_server::CredentialId::try_from(path.strip_prefix(MOD_CREDENTIAL_REVIEW_PREFIX)?).ok()
}

fn mod_proposal_id(path: &str) -> Option<&str> {
    let id = path.strip_prefix(MOD_PROPOSAL_PREFIX)?;
    (!id.is_empty() && !id.contains('/')).then_some(id)
}

fn mod_look_action(path: &str) -> Option<&str> {
    let action = path.strip_prefix(MOD_LOOK_PREFIX)?;
    (!action.is_empty() && !action.contains('/')).then_some(action)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Origin(String);

impl Origin {
    fn parse(origin: &str) -> Result<Self> {
        let parts = UrlParts::parse(origin).context("not a URL")?;
        if !parts.path_and_query.is_empty() {
            bail!("an origin has no path; drop the trailing slash or path");
        }
        if parts.scheme != "https" && parts.scheme != "http" {
            bail!("an origin starts with http:// or https://");
        }
        Ok(Self(parts.origin()))
    }
}

impl std::fmt::Display for Origin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UrlParts {
    scheme: String,
    authority: String,
    path_and_query: String,
}

impl UrlParts {
    fn parse(url: &str) -> Option<Self> {
        let (scheme, rest) = url.split_once("://")?;
        if scheme.is_empty() {
            return None;
        }
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..end];
        if authority.is_empty() {
            return None;
        }
        Some(Self {
            scheme: scheme.to_ascii_lowercase(),
            authority: authority.to_ascii_lowercase(),
            path_and_query: rest[end..].to_owned(),
        })
    }

    fn origin(&self) -> String {
        format!("{}://{}", self.scheme, self.authority)
    }

    fn path(&self) -> &str {
        self.path_and_query
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
    }
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut output = [0u8; 32];
    output.copy_from_slice(&digest);
    output
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(DIGITS[(byte >> 4) as usize] as char);
        text.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    text
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}
