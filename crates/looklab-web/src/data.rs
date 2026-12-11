// SPDX-License-Identifier: AGPL-3.0-or-later
//! Fetching site data and checking every artifact against its version manifest.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use gloo_net::http::Request;
use looklab_model::LookDocument;
use looklab_publish::{
    ArtifactEntry, ArtifactHash, AuditLog, BodyPage, BundleEntry, BundleSelection, CurrentEntry,
    EligibilityEntry, LUT_BYTES, LookArtifact, LookPage, PreparedScene, PreviewBaseline,
    PublishedReportSummary, ReportSummaryEntry, RoundTripReport, SOURCE_LUT_ARTIFACT, Scene,
    SceneIndex, SceneName, SelectionScope, SiteIndex, SitePath, SiteReport, SourceLutPreview,
    SubjectCurrentPage, TargetEligibilitySnapshot, VersionLookShape, VersionManifest,
    VersionSummary, bundle_dir, look_shape, verify_artifact,
};
use looklab_schema::{
    Applicability, BodyRealizationId, ControlEpochId, EligibilitySnapshotId, FirmwareId,
    FixtureDonation, FixtureUpload, LabeledTag, LookId, MatchBundleRevision, MatchBundleRevisionId,
    MatchParams, ModelReportId, ProposalKind, ProposalRef, ProposalView, PublishedTargetId, SimKey,
    SubjectKey, TargetEligibilityStatus, TargetVersion, WbModeKey,
};
use looklab_wasm::prep::{ModuleFunction, default_pow};
use looklab_wasm::{PowParamsSpec, decode_pow_reply, module_fn_id, solve_pow_request};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use wasm_bindgen::JsValue;

use crate::base::{api_url, publication_url};
use crate::proposal_form::FixtureFile;
use crate::webauthn::{self, ActionSignature, PowParameters};
use crate::worker;
use looklab_upload::{RequestDomain, SessionSignature, bind};

#[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
export function looklabNow() { return performance.now(); }
export function looklabMeasure(name, start) { performance.measure(name, {start, end: performance.now()}); }
"#)]
extern "C" {
    #[wasm_bindgen::prelude::wasm_bindgen(js_name = looklabNow)]
    fn performance_now() -> f64;
    #[wasm_bindgen::prelude::wasm_bindgen(js_name = looklabMeasure)]
    fn performance_measure(name: &str, start: f64);
}

pub(crate) enum PreviewStage {
    SceneDecode,
    ScenePrepare,
    SceneReceive,
    LutApply,
    CanvasPaint,
}

pub(crate) fn timed<T>(stage: PreviewStage, operation: impl FnOnce() -> T) -> T {
    let start = performance_now();
    let result = operation();
    let name = match stage {
        PreviewStage::SceneDecode => "looklab.scene.decode",
        PreviewStage::ScenePrepare => "looklab.scene.prepare",
        PreviewStage::SceneReceive => "looklab.scene.receive",
        PreviewStage::LutApply => "looklab.lut.apply",
        PreviewStage::CanvasPaint => "looklab.canvas.paint",
    };
    performance_measure(name, start);
    result
}

#[derive(Clone, Debug, PartialEq)]
pub enum Load<T> {
    Loading,
    Failed(String),
    Ready(T),
}

impl<T> Load<T> {
    pub fn ready(&self) -> Option<&T> {
        match self {
            Self::Ready(value) => Some(value),
            _ => None,
        }
    }
}

thread_local! {
    static SITE_INDEX: std::cell::RefCell<Option<SiteIndex>> = const { std::cell::RefCell::new(None) };
    static REFERENCE_PREVIEW: std::cell::OnceCell<Arc<Vec<u8>>> = const { std::cell::OnceCell::new() };
    static PREPARED_SCENES: std::cell::RefCell<std::collections::VecDeque<(SceneName, bool, PreparedScene)>> = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

pub async fn published_raw(path: &SitePath) -> Result<Vec<u8>, String> {
    get(&publication_url(&format!("/{}", path.as_str()))).await
}

async fn get(path: &str) -> Result<Vec<u8>, String> {
    let response = Request::get(path)
        .send()
        .await
        .map_err(|error| format!("{path}: {error}"))?;
    if !response.ok() {
        return Err(format!("{path}: HTTP {}", response.status()));
    }
    response
        .binary()
        .await
        .map_err(|error| format!("{path}: {error}"))
}

async fn get_json<T: DeserializeOwned>(path: &str) -> Result<T, String> {
    let bytes = get(path).await?;
    serde_json::from_slice(&bytes).map_err(|error| format!("{path}: {error}"))
}

pub async fn index() -> Result<SiteIndex, String> {
    if let Some(index) = SITE_INDEX.with(|cache| cache.borrow().clone()) {
        return Ok(index);
    }
    fetch_index().await
}

/// Verifies the index against the deployment's advertised root and replaces the cached copy.
pub async fn fetch_index() -> Result<SiteIndex, String> {
    let bytes = get(&publication_url("/data/index.json")).await?;
    let expected = expected_site_root().await?;
    let actual = ArtifactHash::of(&bytes);
    if actual.as_str() != expected.as_str() {
        return Err(format!(
            "site index does not match the advertised root: expected {expected}, got {actual}"
        ));
    }
    let mut index: SiteIndex =
        serde_json::from_slice(&bytes).map_err(|error| format!("/data/index.json: {error}"))?;
    for look in &mut index.looks {
        family_display_name(look.kind, look.slug.as_str(), &mut look.name);
    }
    SITE_INDEX.with(|cache| *cache.borrow_mut() = Some(index.clone()));
    Ok(index)
}

/// Published native family names are their slugs; show the camera menu name instead.
fn family_display_name(kind: looklab_model::LookKind, slug: &str, name: &mut String) {
    if kind == looklab_model::LookKind::NativeFamily && name == slug {
        *name = menu_name(&slug.replace('-', "_"));
    }
}

#[derive(Deserialize)]
struct SiteRootReply {
    root: String,
}

async fn expected_site_root() -> Result<String, String> {
    if crate::base::server() == crate::base::Server::Preview {
        let root = crate::site_root();
        if root.is_empty() {
            return Err("this build has no embedded site root digest".to_owned());
        }
        return Ok(root.to_owned());
    }
    get_json::<SiteRootReply>(&crate::base::site_root_url())
        .await
        .map(|reply| reply.root)
}

pub async fn body(make: &str, model: &str) -> Result<BodyPage, String> {
    get_json(&publication_url(&format!(
        "/data/bodies/{make}/{model}.json"
    )))
    .await
}

pub(crate) async fn experimental_body_proposals(
    body: &looklab_schema::BodyId,
) -> Result<Vec<ProposalRef>, String> {
    get_json(&api_url(&format!("/api/body-proposals/{body}"))).await
}

pub(crate) async fn contribution_body_draft(
    body: &looklab_schema::BodyId,
) -> Result<Option<String>, String> {
    let response = Request::get(&api_url(&format!("/api/body-draft/{body}")))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    match response.status() {
        404 => Ok(None),
        _ if response.ok() => response
            .json()
            .await
            .map(Some)
            .map_err(|error| error.to_string()),
        code => Err(format!("Camera settings request failed: HTTP {code}")),
    }
}

pub async fn body_optional(make: &str, model: &str) -> Result<Option<BodyPage>, String> {
    let id = looklab_schema::BodyId::new(&format!("{make}/{model}"))
        .map_err(|error| error.to_string())?;
    if !index().await?.bodies.iter().any(|body| body.id == id) {
        return Ok(None);
    }
    body(make, model).await.map(Some)
}

#[derive(Deserialize)]
struct RegisteredBodies {
    bodies: Vec<looklab_schema::Body>,
}

pub async fn bodies_without_schema() -> Result<Vec<looklab_schema::Body>, String> {
    let reply: RegisteredBodies = get_json(&api_url("/api/body-context")).await?;
    Ok(reply.bodies)
}

enum ManualFetchError {
    /// The page bytes differ from the index entry.
    IndexMismatch(String),
    Other(String),
}

pub async fn manual(
    make: &str,
    model: &str,
) -> Result<Option<looklab_publish::ManualPage>, String> {
    let id = looklab_schema::BodyId::new(&format!("{make}/{model}"))
        .map_err(|error| error.to_string())?;
    match manual_from(&index().await?, &id, make, model).await {
        Ok(page) => Ok(page),
        // A publication since the index was cached replaces the page.
        Err(ManualFetchError::IndexMismatch(_)) => {
            manual_from(&fetch_index().await?, &id, make, model)
                .await
                .map_err(|error| match error {
                    ManualFetchError::IndexMismatch(message) | ManualFetchError::Other(message) => {
                        message
                    }
                })
        }
        Err(ManualFetchError::Other(message)) => Err(message),
    }
}

async fn manual_from(
    index: &SiteIndex,
    id: &looklab_schema::BodyId,
    make: &str,
    model: &str,
) -> Result<Option<looklab_publish::ManualPage>, ManualFetchError> {
    let Some(summary) = index.manuals.iter().find(|manual| manual.id == *id) else {
        return Ok(None);
    };
    let path = summary.artifact.path.as_str();
    let bytes = get(&publication_url(&format!("/{path}")))
        .await
        .map_err(ManualFetchError::Other)?;
    let digest = ArtifactHash::of(&bytes);
    if digest != summary.artifact.sha256 || bytes.len() as u64 != summary.artifact.bytes {
        return Err(ManualFetchError::IndexMismatch(format!(
            "{make}/{model}: manual page does not match the site index: expected {}, got {digest}",
            summary.artifact.sha256
        )));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| ManualFetchError::Other(format!("/{path}: {error}")))
}

pub async fn look(slug: &str) -> Result<LookPage, String> {
    let mut page: LookPage =
        get_json(&publication_url(&format!("/data/looks/{slug}.json"))).await?;
    family_display_name(page.kind, page.slug.as_str(), &mut page.name);
    Ok(page)
}

pub async fn proposal(id: &ProposalRef) -> Result<looklab_schema::ProposalDetailView, String> {
    get_json(&api_url(&format!("/api/proposals/{}/detail", id.as_str()))).await
}

pub async fn audit_log() -> Result<AuditLog, String> {
    get_json(&publication_url("/data/audit-log.json")).await
}

pub async fn scenes() -> Result<SceneIndex, String> {
    Ok(SceneIndex {
        format: looklab_publish::SCENE_FORMAT.to_owned(),
        scenes: index().await?.scenes,
    })
}

pub async fn recipes() -> Result<Vec<looklab_trust::RecipeLeaderboard>, String> {
    get_json(&api_url("/api/recipes")).await
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct WantedFile {
    pub bounties: Vec<looklab_trust::Bounty>,
    #[serde(default)]
    pub evidence_requests: Vec<looklab_schema::EvidenceRequestWire>,
    #[serde(default)]
    pub settings_mapping_requests: Vec<SettingsMappingRequest>,
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct SettingsMappingRequest {
    pub body: looklab_schema::BodyId,
    pub make: String,
    pub model: String,
}

pub async fn wanted() -> Result<WantedFile, String> {
    get_json(&api_url("/bounties.json")).await
}

/// The wanted-shot requests, when the API is available.
pub async fn wanted_optional() -> Option<WantedFile> {
    if !crate::base::server_available() {
        return None;
    }
    wanted().await.ok()
}

/// The Look an evidence request is about, when the publication names one.
///
/// A per-realization request resolves through its body page, whose native-sim
/// cards name the Look each `(epoch, sim)` realization belongs to.
pub fn evidence_look<'a>(
    index: &'a SiteIndex,
    bodies: &'a [BodyPage],
    request: &looklab_schema::EvidenceRequestWire,
) -> Option<&'a looklab_model::file::Slug> {
    match &request.subject {
        looklab_schema::ModelSubject::SharedFamily { family } => index
            .looks
            .iter()
            .find(|look| look.slug.as_str() == family.as_str())
            .map(|look| &look.slug),
        looklab_schema::ModelSubject::BodyRealization { realization } => bodies
            .iter()
            .find(|body| body.id == realization.body)
            .and_then(|body| {
                body.native_looks.iter().find(|card| {
                    card.epoch == realization.epoch.get() && card.sim_key == realization.native_sim
                })
            })
            .map(|card| &card.look),
    }
}

/// The colour request of a public Look's latest published version (docs/05 §8.1).
pub fn look_wanted_colours(
    index: &SiteIndex,
    look: &looklab_model::file::Slug,
) -> Vec<looklab_publish::HueSector> {
    index
        .looks
        .iter()
        .filter(|candidate| candidate.visibility == looklab_publish::LookVisibility::Public)
        .find(|candidate| &candidate.slug == look)
        .and_then(looklab_publish::LookSummary::latest)
        .map(|version| version.wanted_colours.clone())
        .unwrap_or_default()
}

/// Whether the Look an evidence request names has a published version.
pub fn evidence_look_published(
    index: &SiteIndex,
    bodies: &[BodyPage],
    request: &looklab_schema::EvidenceRequestWire,
) -> bool {
    evidence_look(index, bodies, request).is_some_and(|slug| {
        index
            .looks
            .iter()
            .any(|look| &look.slug == slug && !look.versions.is_empty())
    })
}

/// The active request for the independent captures a Look still needs.
pub fn missing_captures(wanted: &WantedFile, index: &SiteIndex, look: &str) -> Option<String> {
    wanted
        .evidence_requests
        .iter()
        .find(|request| {
            request.kind == looklab_schema::EvidenceRequestKind::MissingIndependentCaptures
                && evidence_look(index, &[], request).is_some_and(|slug| slug.as_str() == look)
        })
        .map(|request| request.detail.clone())
}

pub async fn scene(name: &str) -> Result<PreparedScene, String> {
    load_scene(name, false).await
}

pub async fn scene_thumbnail(name: &str) -> Result<PreparedScene, String> {
    load_scene(name, true).await
}

fn reference_scene(png: &[u8]) -> Result<PreparedScene, JsValue> {
    let name =
        SceneName::new("scene-reference").map_err(|error| JsValue::from_str(&error.to_string()))?;
    Scene::from_png(name, png)
        .map(PreparedScene::new)
        .map_err(|error| JsValue::from_str(&error.to_string()))
}

#[wasm_bindgen::prelude::wasm_bindgen]
pub fn looklab_prepare_scene_reference(png: &[u8]) -> Result<Vec<u8>, JsValue> {
    reference_scene(png).map(|scene| scene.to_bytes())
}

#[wasm_bindgen::prelude::wasm_bindgen]
pub fn looklab_render_scene_reference(png: &[u8], lut: &[u8]) -> Result<Vec<u8>, JsValue> {
    looklab_publish::render_preview(lut, &reference_scene(png)?)
        .map_err(|error| JsValue::from_str(&error.to_string()))
}

async fn load_scene(name: &str, thumbnail: bool) -> Result<PreparedScene, String> {
    if let Some(scene) = PREPARED_SCENES.with(|cache| {
        cache
            .borrow()
            .iter()
            .find(|(key, small, _)| key.as_str() == name && *small == thumbnail)
            .map(|(_, _, scene)| scene.clone())
    }) {
        return Ok(scene);
    }
    let index = index().await?;
    let summary = index
        .scenes
        .iter()
        .find(|scene| scene.name.as_str() == name)
        .ok_or_else(|| format!("unknown scene `{name}`"))?;
    let (path, hash, size, width, height) = if thumbnail {
        let t = &summary.thumbnail;
        (&t.path, &t.sha256, t.bytes, t.width, t.height)
    } else {
        (
            &summary.path,
            &summary.sha256,
            summary.bytes,
            summary.width,
            summary.height,
        )
    };
    let bytes = get(&publication_url(&format!("/{}", path.as_str()))).await?;
    let digest = ArtifactHash::of(&bytes);
    if &digest != hash || bytes.len() as u64 != size {
        return Err(format!(
            "scene `{name}` does not match the site index: expected {}, got {digest}",
            hash
        ));
    }
    let scene_name = SceneName::new(name).map_err(|error| error.to_string())?;
    let mut prepared = if thumbnail {
        let scene = timed(PreviewStage::SceneDecode, || {
            Scene::from_png(scene_name, &bytes)
        })
        .map_err(|error| error.to_string())?;
        timed(PreviewStage::ScenePrepare, || PreparedScene::new(scene))
    } else {
        worker::prepare_scene(scene_name, &bytes).await?
    };
    if prepared.width() != width || prepared.height() != height {
        return Err(format!(
            "scene `{name}` dimensions do not match the site index"
        ));
    }
    prepared.scene.kind = summary.kind;
    prepared.scene.title = summary.title.clone();
    prepared.scene.credit = summary.credit.clone();
    PREPARED_SCENES.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.push_back((prepared.scene.name.clone(), thumbnail, prepared.clone()));
        while cache
            .iter()
            .map(|(_, _, scene)| scene.pixels())
            .sum::<usize>()
            > 2_000_000
        {
            cache.pop_front();
        }
    });
    Ok(prepared)
}

pub fn artifact<'a>(version: &'a LoadedVersion, name: &str) -> Option<&'a [u8]> {
    version
        .artifacts
        .iter()
        .find(|(entry, _)| entry == name)
        .map(|(_, bytes)| bytes.as_slice())
}

/// What a published version contains.
#[derive(Clone, Debug)]
pub enum VersionContent {
    /// Layered coefficients and the measurements they produce.
    Layered(Box<LayeredVersion>),
    /// A source LUT and its composition preview, without fitted layers.
    SourcePreview(Box<SourceLutPreview>),
}

#[derive(Clone, Debug)]
pub struct LayeredVersion {
    pub document: LookDocument,
    pub diagnostics: looklab_report::LookDiagnostics,
}

impl LayeredVersion {
    pub fn exposure_reference_label(&self) -> String {
        looklab_report::compare::exposure_reference_label(self.diagnostics.exposure_origin_sd)
    }
}

#[derive(Clone, Debug)]
pub struct LoadedVersion {
    pub manifest: VersionManifest,
    pub content: VersionContent,
    pub lut: Arc<Vec<u8>>,
    pub artifacts: Vec<(String, Vec<u8>)>,
}

/// The label a source-only preview carries instead of a measured character.
pub fn source_preview_label(preview: &SourceLutPreview) -> String {
    let mut label = match &preview.preview.baseline {
        PreviewBaseline::NeutralFallback => {
            "Preview only. No measured rendering of the declared base is available, so the published preview applies the source LUT over the neutral baseline.".to_owned()
        }
        PreviewBaseline::Approximated { base } => format!(
            "Preview only. The published preview applies the source LUT over {}, an identified approximation of the declared base.",
            plain_base_label(base)
        ),
    };
    match preview.encoding.base() {
        Some(base) => label.push_str(&format!(
            " The declared base ({}) is not measured, so this version has no measured character.",
            plain_base_label(base)
        )),
        None => label.push_str(" This version has no measured character."),
    }
    label
}

/// A one-line character for a source-only preview, where a measured character would go.
pub fn source_preview_character(preview: &SourceLutPreview) -> String {
    match &preview.preview.baseline {
        PreviewBaseline::NeutralFallback => {
            "A preview of a source LUT, built on the neutral baseline.".to_owned()
        }
        PreviewBaseline::Approximated { .. } => {
            "A preview of a source LUT, built on an approximation of its declared base.".to_owned()
        }
    }
}

/// The composition the source-only preview applies, in pipeline order.
pub fn source_preview_composition(preview: &SourceLutPreview) -> String {
    let base = match &preview.preview.baseline {
        PreviewBaseline::NeutralFallback => "the neutral baseline".to_owned(),
        PreviewBaseline::Approximated { base } => {
            format!("{} (an approximation)", plain_base_label(base))
        }
    };
    let input = match preview.encoding.base() {
        Some(_) => base,
        None => "the declared scene-referred encoding".to_owned(),
    };
    format!("scene colour, then {input}, then the look's LUT, then sRGB")
}

/// A slug or body id as words, for text a photographer reads.
pub(crate) fn plain_id(id: &str) -> String {
    id.split(['-', '_', '.'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// A base reference in plain words, without a raw `slug@version` identity.
pub(crate) fn plain_base_label(base: &looklab_model::file::BaseReference) -> String {
    match base {
        looklab_model::file::BaseReference::Look { slug, .. }
            if slug.as_str() == looklab_model::file::NEUTRAL_BASELINE_SLUG =>
        {
            "the neutral baseline".to_owned()
        }
        looklab_model::file::BaseReference::Look { slug, version } => format!(
            "the {} look, version {}",
            plain_id(slug.as_str()),
            version.as_str()
        ),
        looklab_model::file::BaseReference::BodyRealization { body, .. } => {
            format!("the {} camera rendering", plain_id(body.as_str()))
        }
        looklab_model::file::BaseReference::FamilyRendering {
            maker, rendering, ..
        } => format!("{maker} {rendering}"),
    }
}

/// The exact base identity, for technical details.
pub(crate) fn base_label(base: &looklab_model::file::BaseReference) -> String {
    looklab_match::base_label(base)
}

fn version_summary<'a>(
    index: &'a SiteIndex,
    slug: &str,
    version: &str,
) -> Result<&'a VersionSummary, String> {
    index
        .looks
        .iter()
        .find(|look| look.slug.as_str() == slug)
        .and_then(|look| {
            look.versions
                .iter()
                .find(|entry| entry.version.as_str() == version)
        })
        .ok_or_else(|| format!("{slug} {version} is not listed in the site index"))
}

async fn verified_manifest(
    slug: &str,
    version: &str,
    summary: &VersionSummary,
) -> Result<VersionManifest, String> {
    let bytes = get(&publication_url(&format!(
        "/data/looks/{slug}/{version}/manifest.json"
    )))
    .await?;
    let digest = ArtifactHash::of(&bytes);
    if digest != summary.manifest_sha256 || bytes.len() as u64 != summary.manifest_bytes {
        return Err(format!(
            "{slug} {version}: manifest does not match the site index: expected {}, got {digest}",
            summary.manifest_sha256
        ));
    }
    let manifest: VersionManifest =
        serde_json::from_slice(&bytes).map_err(|error| format!("{slug} {version}: {error}"))?;
    if manifest.look.as_str() != slug || manifest.version.as_str() != version {
        return Err(format!(
            "{slug} {version}: the manifest identifies {} {}",
            manifest.look, manifest.version
        ));
    }
    Ok(manifest)
}

/// Downloads and verifies only the preview LUT.
///
/// # Errors
/// Reports a missing manifest entry, a hash mismatch or a wrong LUT length.
pub async fn preview(slug: &str, version: &str) -> Result<Arc<Vec<u8>>, String> {
    let index = index().await?;
    let summary = version_summary(&index, slug, version)?;
    let manifest = verified_manifest(slug, version, summary).await?;
    let entry = manifest
        .artifacts
        .iter()
        .find(|entry| matches!(LookArtifact::of(&entry.name), LookArtifact::PreviewLut))
        .ok_or_else(|| format!("{slug} {version}: no preview LUT in the manifest"))?;
    let bytes = get(&publication_url(&format!(
        "/data/looks/{slug}/{version}/{}",
        entry.name.as_str()
    )))
    .await?;
    verify_artifact(&manifest, &entry.name, &bytes)
        .map_err(|error| format!("{slug} {version}: {error}"))?;
    if bytes.len() != LUT_BYTES {
        return Err(format!(
            "{slug} {version}: preview LUT has {} bytes",
            bytes.len()
        ));
    }
    Ok(Arc::new(bytes))
}

pub async fn reference_preview() -> Result<Option<Arc<Vec<u8>>>, String> {
    if let Some(preview) = REFERENCE_PREVIEW.with(|cache| cache.get().cloned()) {
        return Ok(Some(preview));
    }
    let index = index().await?;
    let Some(preview) = index.reference_preview else {
        return Ok(None);
    };
    let bytes = get(&publication_url(&format!("/{}", preview.path.as_str()))).await?;
    if bytes.len() != LUT_BYTES
        || bytes.len() as u64 != preview.bytes
        || ArtifactHash::of(&bytes) != preview.sha256
    {
        return Err("The neutral preview could not be verified. Reload to try again.".to_owned());
    }
    let bytes = Arc::new(bytes);
    REFERENCE_PREVIEW.with(|cache| {
        let _ = cache.set(bytes.clone());
    });
    Ok(Some(bytes))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CardUse {
    Download,
    VerifyRenderTag,
}

pub async fn card(slug: &str, version: &str, purpose: CardUse) -> Result<Vec<u8>, String> {
    let index = match purpose {
        CardUse::Download => fetch_index().await?,
        CardUse::VerifyRenderTag => index().await?,
    };
    let look = index
        .looks
        .iter()
        .find(|look| look.slug.as_str() == slug)
        .ok_or_else(|| format!("{slug} is not listed in the site index"))?;
    let summary = version_summary(&index, slug, version)?;
    crate::selection::card_request_scope(look, summary, &index, purpose)?;
    let manifest = verified_manifest(slug, version, summary).await?;
    if look_shape(&manifest).map_err(|error| format!("{slug} {version}: {error}"))?
        == VersionLookShape::SourcePreview
    {
        return Err("This version is a preview only, so there is no card file.".to_owned());
    }
    let entry = manifest
        .artifacts
        .iter()
        .find(|entry| matches!(LookArtifact::of(&entry.name), LookArtifact::Card))
        .ok_or_else(|| "This version has no card file.".to_owned())?;
    let bytes = get(&publication_url(&format!(
        "/data/looks/{slug}/{version}/{}",
        entry.name.as_str()
    )))
    .await?;
    verify_artifact(&manifest, &entry.name, &bytes)
        .map_err(|error| format!("{slug} {version}: {error}"))?;
    Ok(bytes)
}

pub async fn version(slug: &str, version: &str) -> Result<LoadedVersion, String> {
    load_version(slug, version, VersionPurpose::Browse).await
}

pub async fn match_version(slug: &str, version: &str) -> Result<LoadedVersion, String> {
    load_version(slug, version, VersionPurpose::Match).await
}

pub struct ExportTarget {
    pub manifest_sha256: ArtifactHash,
    pub bytes: Vec<u8>,
    pub scope: SelectionScope,
    pub blockers: Vec<String>,
}

pub async fn export_target(
    slug: &looklab_model::file::Slug,
    version: &looklab_model::file::LookVersion,
    expected_manifest: Option<&ArtifactHash>,
) -> Result<ExportTarget, String> {
    let index = fetch_index().await?;
    let summary = version_summary(&index, slug.as_str(), version.as_str())?;
    if !summary.matchable {
        return Err("This version cannot be exported to an editing app.".to_owned());
    }
    if summary.support == looklab_publish::PublishedSupport::EarlyEstimate {
        return Err(
            "This version is an experimental early estimate, and export validation needs a supported probe. There is no editing-app export for it."
                .to_owned(),
        );
    }
    if !summary.permits_new_outputs() {
        return Err("This version is no longer valid, so this export is unavailable.".to_owned());
    }
    if expected_manifest.is_some_and(|expected| expected != &summary.manifest_sha256) {
        return Err("This export's files differ from the saved version.".to_owned());
    }
    let manifest = verified_manifest(slug.as_str(), version.as_str(), summary).await?;
    if look_shape(&manifest).map_err(|error| error.to_string())? == VersionLookShape::SourcePreview
    {
        return Err(
            "This version is a preview only, so there is no editing-app export.".to_owned(),
        );
    }
    let artifact = manifest
        .artifacts
        .iter()
        .find(|entry| matches!(LookArtifact::of(&entry.name), LookArtifact::Document))
        .ok_or("The target manifest has no Look document.")?;
    let path = looklab_publish::version_dir(slug, version)
        .map_err(|error| error.to_string())?
        .join(artifact.name.as_str());
    let bytes = published_bytes(&path, artifact.sha256.clone(), artifact.bytes).await?;
    let document = LookDocument::decode(&bytes).map_err(|error| error.to_string())?;
    if document.file.look.slug != *slug || document.file.look.version != *version {
        return Err("The Look document differs from the pinned target identity.".to_owned());
    }
    if !document.is_matchable() {
        return Err("This look cannot be exported to an editing app.".to_owned());
    }
    let look = index
        .looks
        .iter()
        .find(|look| look.slug == *slug)
        .ok_or("This look is not in the published catalog.")?;
    let (scope, blockers) = crate::selection::catalog_version_scope(look, version, &index);
    if expected_manifest.is_none() && scope == SelectionScope::Unassessed {
        return Err(blockers
            .first()
            .cloned()
            .unwrap_or_else(|| "This version cannot be exported to an editing app.".to_owned()));
    }
    Ok(ExportTarget {
        manifest_sha256: summary.manifest_sha256.clone(),
        bytes,
        scope,
        blockers,
    })
}

pub struct LoadedInterface {
    pub pin: looklab_publish::InterfaceProfileEntry,
    pub manifest: looklab_publish::InterfaceProfileManifest,
    pub definition: String,
    pub profile: looklab_schema::InterfaceProfile,
    pub report: looklab_publish::RoundTripReport,
    pub report_bytes: Vec<u8>,
}

pub async fn interface_profile(
    pin: &looklab_publish::InterfaceProfileEntry,
) -> Result<LoadedInterface, String> {
    let expected_path = looklab_publish::interface_manifest_path(&pin.manifest_sha256)
        .map_err(|error| error.to_string())?;
    if pin.manifest != expected_path {
        return Err("The editing-app manifest path differs from its revision.".to_owned());
    }
    let manifest_bytes = published_bytes(
        &pin.manifest,
        pin.manifest_sha256.clone(),
        pin.manifest_bytes,
    )
    .await?;
    let manifest: looklab_publish::InterfaceProfileManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|error| error.to_string())?;
    if manifest.id != pin.id || manifest.name != pin.name {
        return Err("The editing-app manifest differs from its catalog identity.".to_owned());
    }
    let directory =
        looklab_publish::interface_dir(&pin.manifest_sha256).map_err(|error| error.to_string())?;
    let definition = published_raw(&directory.join(manifest.definition.name.as_str())).await?;
    let profile = manifest
        .verify_definition(&definition)
        .map_err(|error| error.to_string())?;
    let report_bytes = published_raw(&directory.join(manifest.report.name.as_str())).await?;
    let report = manifest
        .verify_report(&report_bytes)
        .map_err(|error| error.to_string())?;
    let definition = String::from_utf8(definition).map_err(|error| error.to_string())?;
    Ok(LoadedInterface {
        pin: pin.clone(),
        manifest,
        definition,
        profile,
        report,
        report_bytes,
    })
}

#[derive(Clone, Copy)]
enum VersionPurpose {
    Browse,
    Match,
}

async fn load_version(
    slug: &str,
    version: &str,
    purpose: VersionPurpose,
) -> Result<LoadedVersion, String> {
    let index = match purpose {
        VersionPurpose::Browse => index().await?,
        VersionPurpose::Match => fetch_index().await?,
    };
    let summary = version_summary(&index, slug, version)?;
    if matches!(purpose, VersionPurpose::Match) && !summary.matchable {
        return Err("This version is a preview only and cannot be matched.".to_owned());
    }
    if matches!(purpose, VersionPurpose::Match) && !summary.permits_new_outputs() {
        return Err("This version can no longer be used for matching.".to_owned());
    }
    let manifest = verified_manifest(slug, version, summary).await?;
    let shape = look_shape(&manifest).map_err(|error| format!("{slug} {version}: {error}"))?;
    if matches!(purpose, VersionPurpose::Match) && shape != VersionLookShape::Layered {
        return Err("This version is a preview only and cannot be matched.".to_owned());
    }
    let mut look_bytes = None;
    let mut descriptor = None;
    let mut lut = None;
    let mut artifacts = Vec::with_capacity(manifest.artifacts.len());
    for entry in &manifest.artifacts {
        let is_descriptor = entry.name.as_str() == SOURCE_LUT_ARTIFACT;
        if matches!(purpose, VersionPurpose::Browse)
            && !is_descriptor
            && !matches!(
                LookArtifact::of(&entry.name),
                LookArtifact::Document | LookArtifact::PreviewLut
            )
        {
            continue;
        }
        let bytes = get(&publication_url(&format!(
            "/data/looks/{slug}/{version}/{}",
            entry.name.as_str()
        )))
        .await?;
        verify_artifact(&manifest, &entry.name, &bytes)
            .map_err(|error| format!("{slug} {version}: {error}"))?;
        if is_descriptor {
            descriptor = Some(bytes.clone());
        }
        match LookArtifact::of(&entry.name) {
            LookArtifact::Document => look_bytes = Some(bytes.clone()),
            LookArtifact::PreviewLut => lut = Some(bytes.clone()),
            LookArtifact::Card | LookArtifact::Other => {}
        }
        artifacts.push((entry.name.as_str().to_owned(), bytes));
    }
    let lut = lut.ok_or_else(|| format!("{slug} {version}: no preview LUT"))?;
    if lut.len() != LUT_BYTES {
        return Err(format!(
            "{slug} {version}: preview LUT has {} bytes",
            lut.len()
        ));
    }
    let content = match shape {
        VersionLookShape::Layered => {
            let look_bytes =
                look_bytes.ok_or_else(|| format!("{slug} {version}: no look artifact"))?;
            let document = LookDocument::decode(&look_bytes)
                .map_err(|error| format!("{slug} {version}: {error}"))?;
            let experimental_only = document.file.look.kind
                == looklab_model::LookKind::NativeFamily
                && document.match_refusal() == Some(looklab_model::file::MatchRefusal::Unsupported);
            if matches!(purpose, VersionPurpose::Match)
                && !document.is_matchable()
                && !experimental_only
            {
                return Err("This version is a preview only and cannot be matched.".to_owned());
            }
            let probes = looklab_model::probes::v1();
            let adapter = crate::diagnostics::DocumentLook::new(&document, &probes)
                .map_err(|error| format!("{slug} {version}: {error}"))?;
            let diagnostics = looklab_report::look_diagnostics(&adapter, &probes);
            VersionContent::Layered(Box::new(LayeredVersion {
                document,
                diagnostics,
            }))
        }
        VersionLookShape::SourcePreview => {
            let descriptor =
                descriptor.ok_or_else(|| format!("{slug} {version}: no source LUT descriptor"))?;
            let preview = SourceLutPreview::decode(&descriptor)
                .map_err(|error| format!("{slug} {version}: {error}"))?;
            preview
                .verify_artifacts(&manifest)
                .map_err(|error| format!("{slug} {version}: {error}"))?;
            VersionContent::SourcePreview(Box::new(preview))
        }
    };
    Ok(LoadedVersion {
        manifest,
        content,
        lut: Arc::new(lut),
        artifacts,
    })
}

pub async fn published_bytes(
    path: &SitePath,
    sha256: ArtifactHash,
    bytes: u64,
) -> Result<Vec<u8>, String> {
    let url = publication_url(&format!("/{}", path.as_str()));
    let data = get(&url).await?;
    if data.len() as u64 != bytes || ArtifactHash::of(&data) != sha256 {
        return Err(format!(
            "{} does not match the site index: expected {sha256} ({bytes} bytes), got {} ({} bytes)",
            path.as_str(),
            ArtifactHash::of(&data),
            data.len()
        ));
    }
    Ok(data)
}

pub fn report_entry<'a>(
    index: &'a SiteIndex,
    id: &ModelReportId,
) -> Option<&'a ReportSummaryEntry> {
    index.reports.iter().find(|entry| entry.report == *id)
}

pub async fn report(index: &SiteIndex, id: &ModelReportId) -> Result<SiteReport, String> {
    let entry = report_entry(index, id)
        .ok_or_else(|| format!("report {id} is not listed in the site index"))?;
    let bytes = published_bytes(&entry.path, entry.sha256.clone(), entry.bytes).await?;
    let report: SiteReport = serde_json::from_slice(&bytes)
        .map_err(|error| format!("{}: {error}", entry.path.as_str()))?;
    if report.summary.report != *id {
        return Err(format!("{} names another report", entry.path.as_str()));
    }
    Ok(report)
}

pub fn eligibility_entry<'a>(
    index: &'a SiteIndex,
    id: &EligibilitySnapshotId,
) -> Option<&'a EligibilityEntry> {
    index.eligibility.iter().find(|entry| entry.id == *id)
}

pub async fn eligibility(
    index: &SiteIndex,
    id: &EligibilitySnapshotId,
) -> Result<TargetEligibilitySnapshot, String> {
    let entry = eligibility_entry(index, id)
        .ok_or_else(|| format!("eligibility snapshot {id} is not listed in the site index"))?;
    let bytes = published_bytes(&entry.path, entry.sha256.clone(), entry.bytes).await?;
    let snapshot: TargetEligibilitySnapshot = serde_json::from_slice(&bytes)
        .map_err(|error| format!("{}: {error}", entry.path.as_str()))?;
    if snapshot.id != *id {
        return Err(format!("{} names another snapshot", entry.path.as_str()));
    }
    Ok(snapshot)
}

pub fn current_entry<'a>(index: &'a SiteIndex, subject: &SubjectKey) -> Option<&'a CurrentEntry> {
    index
        .current
        .iter()
        .find(|entry| &entry.subject.key() == subject)
}

pub async fn current(
    index: &SiteIndex,
    subject: &SubjectKey,
) -> Result<SubjectCurrentPage, String> {
    let entry = current_entry(index, subject).ok_or_else(|| {
        format!("current selection for {subject} is not listed in the site index")
    })?;
    let bytes = published_bytes(&entry.path, entry.sha256.clone(), entry.bytes).await?;
    let page: SubjectCurrentPage = serde_json::from_slice(&bytes)
        .map_err(|error| format!("{}: {error}", entry.path.as_str()))?;
    if &page.subject.key() != subject {
        return Err(format!("{} names another subject", entry.path.as_str()));
    }
    Ok(page)
}

pub fn bundle_entry<'a>(
    index: &'a SiteIndex,
    body: &looklab_schema::BodyId,
    epoch: u32,
) -> Option<&'a BundleEntry> {
    index
        .bundles
        .iter()
        .find(|entry| &entry.body == body && entry.epoch == epoch)
}

pub async fn bundle_artifacts(
    _index: &SiteIndex,
    entry: &BundleEntry,
) -> Result<Vec<ArtifactEntry>, String> {
    let bytes = published_bytes(
        &entry.artifacts_path,
        entry.artifacts_sha256.clone(),
        entry.artifacts_bytes,
    )
    .await?;
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("{}: {error}", entry.artifacts_path.as_str()))
}

pub async fn bundle_revision(
    _index: &SiteIndex,
    entry: &BundleEntry,
) -> Result<MatchBundleRevision, String> {
    let bytes = published_bytes(&entry.path, entry.sha256.clone(), entry.bytes).await?;
    let text =
        std::str::from_utf8(&bytes).map_err(|_| format!("{} is not UTF-8", entry.path.as_str()))?;
    let manifest = MatchBundleRevision::parse_manifest(text, 0)
        .map_err(|error| format!("{}: {error}", entry.path.as_str()))?;
    if manifest.id.to_hex() != entry.bundle.to_hex() {
        return Err(format!(
            "{} names another bundle revision",
            entry.path.as_str()
        ));
    }
    Ok(manifest)
}

/// The bundle selection a body page publishes for an epoch.
pub fn selected_bundle(page: &BodyPage, epoch: u32) -> Option<&BundleSelection> {
    page.bundles
        .iter()
        .find(|selection| selection.epoch == epoch && selection.applicability.is_current())
        .or_else(|| {
            page.bundles
                .iter()
                .find(|selection| selection.epoch == epoch)
        })
}

pub fn bundle_sim_entry<'a>(
    index: &'a SiteIndex,
    body: &looklab_schema::BodyId,
    epoch: u32,
    bundle: &str,
) -> Option<&'a BundleEntry> {
    index.bundles.iter().find(|entry| {
        &entry.body == body && entry.epoch == epoch && entry.bundle.to_hex() == bundle
    })
}

/// Whether a report's current selection still applies to its subject.
pub fn report_current(index: &SiteIndex, id: &ModelReportId) -> bool {
    report_entry(index, id).is_some_and(|entry| entry.applicability.is_current())
}

pub fn eligibility_current(index: &SiteIndex, id: &EligibilitySnapshotId) -> bool {
    eligibility_entry(index, id)
        .is_some_and(|entry| entry.status == TargetEligibilityStatus::Eligible)
}

/// The published target locator for a `look@version` pair.
pub fn published_target(
    look: &looklab_model::file::Slug,
    version: &looklab_model::file::LookVersion,
) -> Option<PublishedTargetId> {
    let look = LookId::new(look.as_str()).ok()?;
    let version = version
        .as_str()
        .split('.')
        .next()
        .and_then(|part| part.parse::<u32>().ok())
        .and_then(TargetVersion::new)?;
    Some(PublishedTargetId { look, version })
}

/// The current-projection subject of one camera realization.
pub fn realization_subject(body: &looklab_schema::BodyId, epoch: u32, sim: &SimKey) -> SubjectKey {
    SubjectKey::for_realization(&BodyRealizationId {
        body: body.clone(),
        epoch: ControlEpochId::new(epoch),
        native_sim: sim.clone(),
    })
}

pub(crate) async fn current_realizations(
    index: &SiteIndex,
    page: &BodyPage,
    epoch: u32,
    only_sim: Option<&SimKey>,
) -> BTreeMap<SimKey, SubjectCurrentPage> {
    let mut pages = BTreeMap::new();
    for card in &page.native_looks {
        if card.epoch != epoch || only_sim.is_some_and(|sim| *sim != card.sim_key) {
            continue;
        }
        let subject = realization_subject(&page.id, epoch, &card.sim_key);
        if let Ok(page) = current(index, &subject).await {
            pages.insert(card.sim_key.clone(), page);
        }
    }
    pages
}

#[derive(Default)]
pub(crate) struct BundleModes {
    pub wb: Vec<WbModeKey>,
    /// The firmware versions the realization tables measured.
    pub firmware: Vec<FirmwareId>,
    conditional_firmware: bool,
    /// A current native Look of the epoch has a checked (qualified) result, which a version that
    /// is not measured cannot inherit.
    qualified: bool,
}

impl BundleModes {
    /// The answer changes the result: a conditional table needs a version, two measured
    /// versions differ, and a checked result holds only for its measured version.
    pub(crate) fn needs_firmware_choice(&self) -> bool {
        self.conditional_firmware
            || self.firmware.len() > 1
            || (self.qualified && !self.firmware.is_empty())
    }

    fn add_firmware(&mut self, realization: looklab_schema::MatchRealizationParams) {
        self.conditional_firmware |= !realization.firmware.is_empty()
            && realization.firmware_binding.is_some_and(|binding| {
                binding.owner == looklab_schema::FirmwareOwner::ConditionalRealization
            });
        for entry in realization.firmware {
            if !self.firmware.contains(&entry.firmware) {
                self.firmware.push(entry.firmware);
            }
        }
    }
}

pub(crate) async fn bundle_modes(
    index: &SiteIndex,
    page: &BodyPage,
    epoch: u32,
) -> Result<BundleModes, String> {
    let mut sims_by_bundle = BTreeMap::<_, BTreeSet<_>>::new();
    for (sim, page) in current_realizations(index, page, epoch, None).await {
        for selection in page.bundles.iter().filter(|s| s.applicability.is_current()) {
            sims_by_bundle
                .entry(selection.bundle)
                .or_default()
                .insert(sim.clone());
        }
    }
    let qualified = page
        .native_looks
        .iter()
        .any(|card| card.epoch == epoch && card.scope == SelectionScope::Qualified);
    if sims_by_bundle.is_empty()
        && let Some(selection) = selected_bundle(page, epoch)
    {
        let mut modes = modes_in_bundle(index, page, epoch, selection.bundle, None).await?;
        modes.qualified = qualified;
        return Ok(modes);
    }
    let mut wb_modes = BTreeSet::new();
    let mut firmware = BTreeSet::new();
    let mut conditional_firmware = false;
    let mut error = None;
    for (bundle, sims) in sims_by_bundle {
        match modes_in_bundle(index, page, epoch, bundle, Some(&sims)).await {
            Ok(modes) => {
                wb_modes.extend(modes.wb);
                firmware.extend(modes.firmware);
                conditional_firmware |= modes.conditional_firmware;
            }
            Err(failed) => {
                error.get_or_insert(failed);
            }
        }
    }
    if wb_modes.is_empty()
        && firmware.is_empty()
        && let Some(error) = error
    {
        return Err(error);
    }
    Ok(BundleModes {
        wb: wb_modes.into_iter().collect(),
        firmware: firmware.into_iter().collect(),
        conditional_firmware,
        qualified,
    })
}

async fn modes_in_bundle(
    index: &SiteIndex,
    page: &BodyPage,
    epoch: u32,
    bundle: MatchBundleRevisionId,
    sims: Option<&BTreeSet<SimKey>>,
) -> Result<BundleModes, String> {
    let entry = bundle_sim_entry(index, &page.id, epoch, &bundle.to_hex())
        .ok_or_else(|| "The selected camera bundle is not listed in the site index.".to_owned())?;
    let manifest = bundle_revision(index, entry).await?;
    let Some(hash) = manifest.sims.iter().find_map(|sim| sim.body_params) else {
        return Ok(BundleModes::default());
    };
    let dir = bundle_dir(&manifest.body, epoch, &manifest.id).map_err(|error| error.to_string())?;
    let path = dir.join("body_params.json");
    let bytes = published_raw(&path).await?;
    if ArtifactHash::of(&bytes).as_str() != hash.to_hex() {
        return Err("The body parameters do not match the bundle revision.".to_owned());
    }
    let params: MatchParams =
        serde_json::from_slice(&bytes).map_err(|error| format!("{}: {error}", path.as_str()))?;
    params
        .validate(&manifest.body)
        .map_err(|error| error.to_owned())?;
    let mut modes = BundleModes {
        wb: params.wb.into_iter().map(|entry| entry.mode).collect(),
        ..Default::default()
    };
    for sim in &manifest.sims {
        if sims.is_some_and(|sims| !sims.contains(&sim.native_sim)) {
            continue;
        }
        let Some(hash) = sim.realization_params else {
            continue;
        };
        let path = dir.join(&hash.to_hex());
        let bytes = published_raw(&path).await?;
        if ArtifactHash::of(&bytes).as_str() != hash.to_hex() {
            return Err("A camera settings file does not match the saved version.".to_owned());
        }
        let realization: looklab_schema::MatchRealizationParams = serde_json::from_slice(&bytes)
            .map_err(|error| format!("{}: {error}", path.as_str()))?;
        realization.validate().map_err(|error| error.to_owned())?;
        modes.add_firmware(realization);
    }
    Ok(modes)
}

pub async fn bundle_qualification(
    index: &SiteIndex,
    page: &SubjectCurrentPage,
    sim: &looklab_schema::BundleSimEntry,
    selection: &BundleSelection,
) -> Result<(SelectionScope, Option<PublishedReportSummary>), String> {
    let Some(report_id) = page
        .projections
        .iter()
        .find(|projection| {
            projection.capability == looklab_schema::QualificationCapability::ControlsMatching
                && projection.use_ == looklab_schema::ProjectionUse::QualifiedMatch
                && selection.scope == SelectionScope::Qualified
                && projection.applicability.is_current()
                && matches!(&projection.selected_candidate,
                    Some(looklab_schema::ModelVersionId::BodyRealization { realization })
                        if looklab_schema::RealizationRevisionId::for_version(realization) == sim.realization)
        })
        .and_then(|projection| projection.selected_report)
    else {
        return Ok((if selection.scope == SelectionScope::Qualified { SelectionScope::Unassessed } else { selection.scope }, None));
    };
    let report = report(index, &report_id).await?;
    if report.applicability.is_current() && report_is_passing_controls(&report.summary) {
        Ok((selection.scope, Some(report.summary)))
    } else {
        Ok((SelectionScope::Unassessed, None))
    }
}

/// A film simulation key in menu words.
pub(crate) fn sim_name(sim: &looklab_schema::SimKey) -> String {
    menu_name(sim.as_str())
}

fn menu_name(key: &str) -> String {
    match key {
        "provia" => "PROVIA / Standard".into(),
        "velvia" => "Velvia / Vivid".into(),
        "astia" => "ASTIA / Soft".into(),
        "classic_chrome" => "Classic Chrome".into(),
        "classic_negative" => "Classic Negative".into(),
        "pro_neg_hi" => "PRO Neg. Hi".into(),
        "pro_neg_std" => "PRO Neg. Std".into(),
        "eterna" => "ETERNA / Cinema".into(),
        "eterna_bleach_bypass" => "ETERNA Bleach Bypass".into(),
        "nostalgic_neg" => "Nostalgic Neg.".into(),
        "reala_ace" => "REALA ACE".into(),
        "acros" => "ACROS".into(),
        "acros_ye" => "ACROS + Ye Filter".into(),
        "acros_r" => "ACROS + R Filter".into(),
        "acros_g" => "ACROS + G Filter".into(),
        "monochrome" => "Monochrome".into(),
        "monochrome_ye" => "Monochrome + Ye Filter".into(),
        "monochrome_r" => "Monochrome + R Filter".into(),
        "monochrome_g" => "Monochrome + G Filter".into(),
        "sepia" => "Sepia".into(),
        key => key.replace(['_', '-'], " "),
    }
}

pub fn selection_scope_label(scope: SelectionScope) -> &'static str {
    match scope {
        SelectionScope::Qualified => "Measured for these settings",
        SelectionScope::Experimental => "Experimental",
        SelectionScope::Unassessed => "Not checked",
    }
}

pub fn applicability_label(applicability: &Applicability) -> String {
    match applicability {
        Applicability::Current => "current".to_owned(),
        Applicability::Invalidated { reason } => {
            format!("no longer valid: {}", invalidation_reason_label(*reason))
        }
        Applicability::Unassessed => "not checked".to_owned(),
    }
}

fn invalidation_reason_label(reason: looklab_schema::InvalidationReason) -> &'static str {
    use looklab_schema::InvalidationReason;
    match reason {
        InvalidationReason::Withdrawal => "a contribution was withdrawn",
        InvalidationReason::Exclusion => "evidence was excluded",
        InvalidationReason::IdentityMerge => "two contributor identities were merged",
        InvalidationReason::RootRevocation => "a root admission was revoked",
        InvalidationReason::EvidenceLoss => "its evidence was lost",
        InvalidationReason::TransformReinterpretation => "the input transform was reinterpreted",
        InvalidationReason::ProfileReinterpretation => "the profile was reinterpreted",
        InvalidationReason::SchemaReinterpretation => "the camera schema was reinterpreted",
        InvalidationReason::RuleReinterpretation => "a rule changed",
        InvalidationReason::ModelSourceChange => "a model source changed",
        InvalidationReason::StandingReinterpretation => "contributor standing changed",
        InvalidationReason::EvidenceEligibilityChanged => {
            "contributor evidence eligibility changed"
        }
        InvalidationReason::StandingRevocation => "a contributor's standing was revoked",
        InvalidationReason::CohortReinterpretation => "its evidence group changed",
        InvalidationReason::GaugeReinterpretation => "the exposure gauge changed",
        InvalidationReason::RootWeightingChange => "root weighting changed",
        InvalidationReason::Superseded => "a newer version replaced it",
    }
}

pub fn report_is_passing_controls(report: &PublishedReportSummary) -> bool {
    report.supports_unaided_controls_matching()
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ProposalMessage {
    pub author: MessageAuthor,
    #[serde(default)]
    pub handle: Option<String>,
    pub body: String,
    pub created_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageAuthor {
    Proposer,
    Moderator,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ModeratorProposal {
    pub proposal: ProposalView,
    pub payload: String,
    #[serde(default)]
    pub thread: Vec<ProposalMessage>,
    #[serde(default)]
    pub round_trip: Option<RoundTripReport>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct QueueProposal {
    pub id: ProposalRef,
    pub kind: ProposalKind,
    pub summary: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub(crate) enum ContributionWait {
    SettingsMapping,
    DynamicRangePriority,
    InputTransform { source: String },
    NumericalProgress { message: String },
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ReviewQueue {
    pub proposals: Vec<QueueProposal>,
    #[serde(default)]
    pub failed_gates: Vec<FailedGate>,
    #[serde(default)]
    pub fit_holds: Vec<FitHold>,
    #[serde(default)]
    pub(crate) numerical_blockers: Vec<NumericalBlocker>,
    #[serde(default)]
    pub fit_sample_notices: Vec<looklab_schema::FitSampleNotice>,
    #[serde(default)]
    pub pinned_capture_notices: Vec<looklab_schema::PinnedCaptureNotice>,
    #[serde(default)]
    pub serial_reuse: Vec<SerialReuseFlag>,
    #[serde(default)]
    pub nominations: Vec<EndorsementNomination>,
    #[serde(default)]
    pub manual_checks: Vec<looklab_schema::ManualCheckReview>,
    #[serde(default)]
    pub manual_conflicts: Vec<looklab_schema::ManualCheckConflict>,
}

pub(crate) fn fit_sample_notice_label(notice: &looklab_schema::FitSampleNotice) -> String {
    let fit = &notice.fit;
    let count = notice.counts.excluded.samples;
    let samples = if count == 1 { "sample" } else { "samples" };
    let verb = if count == 1 { "wasn't" } else { "weren't" };
    match notice.counts.excluded.reason {
        looklab_schema::SampleExclusionReason::PinnedLookDomain => format!(
            "{} / {} / {} fit revision {}: {count} {samples} fell outside the Look's range and {verb} used ({} samples used)",
            fit.realization.body,
            fit.realization.native_sim.as_str(),
            fit.target.to_key(),
            fit.version.get(),
            notice.counts.used,
        ),
    }
}

pub(crate) fn pinned_capture_status(notice: &looklab_schema::PinnedCaptureNotice) -> &'static str {
    use looklab_schema::{CaptureUnusableReason, NotFittedReason, PinnedFitScope};
    if notice.used_while_other_stage_waits() {
        return match notice.scope {
            PinnedFitScope::Recipe => "Your recipe renders were used.",
            PinnedFitScope::Realization => {
                "Your built-in look photos with default settings were used."
            }
            PinnedFitScope::ExperimentalCalibration => "Your photos were used.",
        };
    }
    match (notice.waiting, notice.eligibility.unusable) {
        (Some(NotFittedReason::NoUsableCapture), _)
            if notice.complementary_published_revision.is_some() =>
        {
            match notice.scope {
                PinnedFitScope::Realization => {
                    "Your built-in look photos with default settings are kept but couldn't be used for this fit yet: their starting exposure or white balance falls outside the range the Look covers."
                }
                PinnedFitScope::Recipe => {
                    "Your recipe renders are kept but couldn't be used for this fit yet: their starting exposure or white balance falls outside the range the Look covers."
                }
                PinnedFitScope::ExperimentalCalibration => {
                    "Your upload is kept. This fit couldn't be run yet: the photos' starting exposure or white balance fall outside the range the Look covers. A moderator can see the details."
                }
            }
        }
        (Some(NotFittedReason::NoUsableCapture), _) => {
            "Your upload is kept. This fit couldn't be run yet: the photos' starting exposure or white balance fall outside the range the Look covers. A moderator can see the details."
        }
        (_, Some(CaptureUnusableReason::StartingStateOutsidePinnedLookDomain)) => {
            "This photo was kept but couldn't be used for this fit: its starting exposure or white balance falls outside the range the Look covers."
        }
        (None, None) => "Capture usable",
    }
}

pub(crate) fn pinned_capture_admin_label(notice: &looklab_schema::PinnedCaptureNotice) -> String {
    let counts = &notice.eligibility;
    let reason = match (notice.waiting, counts.unusable) {
        (Some(looklab_schema::NotFittedReason::NoUsableCapture), _) => {
            "No usable capture: starting state outside the Look's domain"
        }
        (_, Some(looklab_schema::CaptureUnusableReason::StartingStateOutsidePinnedLookDomain)) => {
            "Unusable capture: starting state outside the Look's domain"
        }
        (None, None) => "Capture usable",
    };
    format!(
        "{} / {} / {} / {} fit {}{}: image {}: {} rows offered, {} used, {} excluded; {} (starting exposure {}, WB log R {}, WB log B {})",
        notice.subject.body,
        notice.subject.native_sim.as_str(),
        notice.target.to_key(),
        notice.scope.as_str(),
        notice.fit_digest.to_hex(),
        if notice.completed {
            ""
        } else {
            " (unfinished)"
        },
        notice.image.as_str(),
        counts.offered,
        counts.used,
        counts.excluded.samples,
        reason,
        counts.starting_nuisances.exposure,
        counts.starting_nuisances.wb_log_r,
        counts.starting_nuisances.wb_log_b,
    )
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub(crate) struct NumericalBlocker {
    pub kind: NumericalBlockerKind,
    pub scope: NumericalBlockerScope,
    pub body: Option<looklab_schema::BodyId>,
    pub look: Option<looklab_upload::LookSlug>,
    pub blocked_at: BlockedAt,
    pub input_digest: looklab_schema::Sha256Hex,
    pub failure: Option<looklab_schema::NumericalFailure>,
    pub added_evidence: Vec<looklab_schema::NumericalEvidence>,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NumericalBlockerKind {
    Calibration,
    Family,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub(crate) struct NumericalBlockerScope(String);

impl NumericalBlockerScope {
    pub fn into_inner(self) -> String {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub(crate) struct BlockedAt(i64);

impl BlockedAt {
    pub fn unix_seconds(self) -> i64 {
        self.0
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct FitHold {
    pub look: looklab_upload::LookSlug,
    pub consecutive: u32,
    pub first_attempt: i64,
    pub last_attempt: i64,
    pub diagnostics: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct FailedGate {
    pub look: looklab_upload::LookSlug,
    pub version: looklab_trust::VersionId,
    pub report: FailedGateReport,
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct FailedGateReport {
    pub passed: Option<bool>,
    #[serde(default)]
    pub violations: Vec<looklab_trust::Violation>,
    pub root_previous: Option<looklab_trust::RootGateReport>,
    pub root_anchor: Option<looklab_trust::RootGateReport>,
    pub drift_previous: Option<looklab_trust::DriftGateReport>,
    pub drift_anchor: Option<looklab_trust::DriftGateReport>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct SerialReuseFlag {
    pub contributions: Vec<looklab_publish::ContributionRef>,
    pub credentials: Vec<looklab_publish::CredentialRef>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct EndorsementNomination {
    pub credential: looklab_publish::CredentialRef,
    pub display_handle: Option<crate::webauthn::DisplayHandle>,
    pub accepted_contributions: AcceptedContributions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct AcceptedContributions(u64);

impl AcceptedContributions {
    pub fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Approve,
    Reject,
    RequestInfo,
}

impl Decision {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Reject => "reject",
            Self::RequestInfo => "request_info",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct SnapshotRecord {
    pub version: u64,
    pub content_hash: String,
    pub files: usize,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct DecisionReceipt {
    #[serde(default)]
    pub snapshot: Option<SnapshotRecord>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Submitted {
    pub view: ProposalView,
}

#[derive(Deserialize)]
struct ThreadReply {
    #[serde(default)]
    messages: Vec<ProposalMessage>,
}

#[derive(Serialize)]
struct SessionFields<'a> {
    nonce: &'a str,
    session_signature: SessionSignature,
}

#[derive(Serialize)]
struct ConfirmationSigningBody<'a> {
    proposal_id: &'a str,
    tags: &'a [LabeledTag],
}

#[derive(Serialize)]
struct ConfirmRequest<'a> {
    nonce: &'a str,
    session_signature: SessionSignature,
    proposal_id: &'a str,
    tags: &'a [LabeledTag],
}

#[derive(Serialize)]
struct ThreadSigningBody<'a> {
    proposal_id: &'a str,
}

#[derive(Serialize)]
struct ThreadRequest<'a> {
    nonce: &'a str,
    session_signature: SessionSignature,
    proposal_id: &'a str,
}

#[derive(Serialize)]
struct ProposerMessageSigningBody<'a> {
    proposal_id: &'a str,
    body: &'a str,
}

#[derive(Serialize)]
struct ProposerMessageRequest<'a> {
    nonce: &'a str,
    session_signature: SessionSignature,
    proposal_id: &'a str,
    body: &'a str,
}

#[derive(Serialize)]
struct ModerationDecisionRequest<'a> {
    nonce: &'a str,
    session_signature: SessionSignature,
    proposal_id: &'a str,
    decision: Decision,
    reason: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    correction: Option<&'a str>,
}

#[derive(Serialize)]
struct ModerationMessageRequest<'a> {
    nonce: &'a str,
    session_signature: SessionSignature,
    proposal_id: &'a str,
    body: &'a str,
}

#[derive(Serialize)]
struct LookListingRequest<'a> {
    nonce: &'a str,
    session_signature: SessionSignature,
    look: &'a str,
    reason: &'a str,
}

#[derive(Serialize)]
struct RevertLookRequest<'a> {
    nonce: &'a str,
    session_signature: SessionSignature,
    look: &'a str,
    target_version: u32,
    rejected_contributions: &'a [String],
    reason: &'a str,
}

#[derive(Serialize)]
struct IntakeBlockRequest<'a> {
    nonce: &'a str,
    session_signature: SessionSignature,
    credential: &'a str,
    reason: &'a str,
}

#[derive(Serialize)]
struct ReAnchorLookRequest<'a> {
    nonce: &'a str,
    session_signature: SessionSignature,
    look: &'a str,
    version: u32,
    reason: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestorationHold {
    DependencyInvalidated,
    DependencyHistoryUnavailable,
    CurrentTargetUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Restoration {
    Current,
    HistoricalNeedsRebuild { reason: RestorationHold },
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct IntakeBlockReceipt {
    pub credential: String,
    pub blocked_at: i64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CredentialEvidenceStatus {
    pub credential: looklab_publish::CredentialRef,
    pub display_handle: Option<String>,
    pub excluded_at: Option<i64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CredentialEvidenceReview {
    pub selected: CredentialEvidenceStatus,
    pub serial_candidates: Vec<CredentialEvidenceStatus>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ReAnchorReceipt {
    pub look: looklab_upload::LookSlug,
    pub version: u32,
    pub reason: String,
    pub anchored_at: i64,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct RevertReceipt {
    pub look: looklab_upload::LookSlug,
    pub target_version: u32,
    pub new_version: u32,
    pub rejected: Vec<String>,
    pub restoration: Restoration,
    pub lut_dependents: Vec<RevertVersionRef>,
    pub refit_queued: bool,
    pub reverted_at: i64,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct RevertVersionRef {
    pub look: looklab_upload::LookSlug,
    pub version: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LookListingAction {
    Hide,
    Remove,
    Relist,
}

impl LookListingAction {
    fn path(self) -> String {
        format!("/api/mod/look/{self}")
    }
}

impl core::fmt::Display for LookListingAction {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Hide => "hide",
            Self::Remove => "remove",
            Self::Relist => "relist",
        })
    }
}

/// # Errors
/// Reports a missing session or a server failure.
pub async fn moderation_queue() -> Result<ReviewQueue, String> {
    let path = api_url("/api/mod/queue");
    let request = webauthn::signed_get("/api/mod/queue", RequestDomain::ModQueue).await?;
    api_send(&path, request).await
}

/// # Errors
/// Reports a missing session or a server failure.
pub async fn moderator_proposal(id: &ProposalRef) -> Result<ModeratorProposal, String> {
    let proposal = format!("/api/mod/proposal/{}", id.as_str());
    let path = api_url(&proposal);
    let request = webauthn::signed_get(&proposal, RequestDomain::ModProposal).await?;
    api_send(&path, request).await
}

/// # Errors
/// Reports a missing session, a missing reason or a server failure.
pub async fn decide(
    id: &ProposalRef,
    decision: Decision,
    reason: &str,
    correction: Option<&str>,
) -> Result<DecisionReceipt, String> {
    let mut parts = vec![
        id.as_str().as_bytes(),
        decision.as_str().as_bytes(),
        reason.as_bytes(),
    ];
    parts.extend(correction.map(str::as_bytes));
    let signed = webauthn::authorized_json(RequestDomain::ModDecision, &bind(&parts)).await?;
    let body = ModerationDecisionRequest {
        nonce: &signed.nonce,
        session_signature: signed.session_signature,
        proposal_id: id.as_str(),
        decision,
        reason,
        correction,
    };
    let path = api_url("/api/mod/decision");
    let request = signed.post(&path, &body).await?;
    api_send(&path, request).await
}

/// # Errors
/// Reports a missing session or a server failure.
pub async fn set_look_listing(
    action: LookListingAction,
    look: &str,
    reason: &str,
) -> Result<(), String> {
    let signed = webauthn::authorized_json(
        RequestDomain::ModLook,
        &bind(&[
            action.to_string().as_bytes(),
            look.as_bytes(),
            reason.as_bytes(),
        ]),
    )
    .await?;
    let body = LookListingRequest {
        nonce: &signed.nonce,
        session_signature: signed.session_signature,
        look,
        reason,
    };
    let path = api_url(&action.path());
    let request = signed.post(&path, &body).await?;
    let _: EmptyReply = api_send(&path, request).await?;
    Ok(())
}

/// # Errors
/// Reports a missing session, an unpublished target, or a server rejection.
pub async fn revert_look(
    look: &str,
    target_version: u32,
    rejected_contributions: &[String],
    reason: &str,
) -> Result<RevertReceipt, String> {
    let version = target_version.to_string();
    let mut parts: Vec<&[u8]> = vec![b"revert", look.as_bytes(), version.as_bytes()];
    parts.extend(
        rejected_contributions
            .iter()
            .map(|id| id.as_str().as_bytes()),
    );
    parts.push(reason.as_bytes());
    let signed = webauthn::authorized_json(RequestDomain::ModLook, &bind(&parts)).await?;
    let body = RevertLookRequest {
        nonce: &signed.nonce,
        session_signature: signed.session_signature,
        look,
        target_version,
        rejected_contributions,
        reason,
    };
    let path = api_url("/api/mod/look/revert");
    let request = signed.post(&path, &body).await?;
    api_send(&path, request).await
}

/// # Errors
/// Reports a missing session or a server rejection.
pub async fn block_intake(credential: &str, reason: &str) -> Result<IntakeBlockReceipt, String> {
    let signed = webauthn::authorized_json(
        RequestDomain::ModBlock,
        &bind(&[credential.as_bytes(), reason.as_bytes()]),
    )
    .await?;
    let body = IntakeBlockRequest {
        nonce: &signed.nonce,
        session_signature: signed.session_signature,
        credential,
        reason,
    };
    let path = api_url("/api/mod/credential/block");
    let request = signed.post(&path, &body).await?;
    api_send(&path, request).await
}

#[derive(Serialize)]
struct CredentialEvidenceRequest<'a> {
    nonce: &'a str,
    session_signature: SessionSignature,
    credential: &'a str,
    action: looklab_publish::CredentialEvidenceAction,
    reason: &'a str,
}

/// # Errors
/// Reports a missing session or a server rejection.
pub async fn review_credential_evidence(
    credential: uuid::Uuid,
) -> Result<CredentialEvidenceReview, String> {
    let route = format!("/api/mod/credential/evidence/{credential}");
    let path = api_url(&route);
    let request = webauthn::signed_get(&route, RequestDomain::ModCredentialReview).await?;
    api_send(&path, request).await
}

/// # Errors
/// Reports a missing session or a server rejection.
pub async fn set_credential_evidence(
    credential: uuid::Uuid,
    action: looklab_publish::CredentialEvidenceAction,
    reason: &str,
) -> Result<CredentialEvidenceStatus, String> {
    let credential = credential.to_string();
    let signed = webauthn::authorized_json(
        RequestDomain::ModCredentialEvidence,
        &bind(&[
            credential.as_bytes(),
            action.as_str().as_bytes(),
            reason.as_bytes(),
        ]),
    )
    .await?;
    let body = CredentialEvidenceRequest {
        nonce: &signed.nonce,
        session_signature: signed.session_signature,
        credential: &credential,
        action,
        reason,
    };
    let path = api_url("/api/mod/credential/evidence");
    let request = signed.post(&path, &body).await?;
    api_send(&path, request).await
}

/// # Errors
/// Reports a missing session, an unreleased version, or a server rejection.
pub async fn reanchor_look(
    look: &str,
    version: u32,
    reason: &str,
) -> Result<ReAnchorReceipt, String> {
    let version_text = version.to_string();
    let signed = webauthn::authorized_json(
        RequestDomain::ModLook,
        &bind(&[
            b"reanchor",
            look.as_bytes(),
            version_text.as_bytes(),
            reason.as_bytes(),
        ]),
    )
    .await?;
    let body = ReAnchorLookRequest {
        nonce: &signed.nonce,
        session_signature: signed.session_signature,
        look,
        version,
        reason,
    };
    let path = api_url("/api/mod/look/reanchor");
    let request = signed.post(&path, &body).await?;
    api_send(&path, request).await
}

/// # Errors
/// Reports a missing session or a server failure.
pub async fn moderator_message(id: &ProposalRef, body: &str) -> Result<(), String> {
    let signed = webauthn::authorized_json(
        RequestDomain::ModMessage,
        &bind(&[id.as_str().as_bytes(), body.as_bytes()]),
    )
    .await?;
    let request_body = ModerationMessageRequest {
        nonce: &signed.nonce,
        session_signature: signed.session_signature,
        proposal_id: id.as_str(),
        body,
    };
    let path = api_url("/api/mod/proposal-message");
    let request = signed.post(&path, &request_body).await?;
    let _: EmptyReply = api_send(&path, request).await?;
    Ok(())
}

/// Posts the canonical confirmation request bytes from `looklab-wasm`.
///
/// # Errors
/// Reports a server rejection or a malformed request.
pub async fn submit_manual_confirmation(
    body: &[u8],
) -> Result<looklab_schema::ManualConfirmationSubmission, String> {
    let token = webauthn::stored_token().await?;
    submit_manual_confirmation_with_token(body, &token).await
}

pub(crate) async fn submit_manual_confirmation_with_token(
    body: &[u8],
    token: &webauthn::StatusToken,
) -> Result<looklab_schema::ManualConfirmationSubmission, String> {
    let path = api_url("/api/manual-confirmations");
    let request = Request::post(&path)
        .header("Authorization", &format!("Bearer {}", token.as_str()))
        .header("Content-Type", "application/json")
        .body(Some(JsValue::from(js_sys::Uint8Array::from(body))))
        .map_err(|error| error.to_string())?;
    api_send(&path, request).await
}

/// Posts the canonical withdraw request bytes from `looklab-wasm`.
///
/// # Errors
/// Reports a server rejection or a malformed request.
pub async fn withdraw_manual_confirmation(
    camera: &looklab_schema::BodyId,
    signed: &ActionSignature,
) -> Result<(), String> {
    let body =
        looklab_wasm::manual_withdraw_request(camera, &signed.nonce, signed.session_signature)
            .map_err(|error| error.to_string())?;
    let path = api_url("/api/manual-confirmations/withdraw");
    let request = signed.post_bytes(&path, &body).await?;
    api_send_empty(&path, request).await
}

/// # Errors
/// Reports a server rejection or a malformed response.
pub async fn manual_summary(
    make: &str,
    model: &str,
) -> Result<looklab_schema::ManualConfirmationSummary, String> {
    get_json(&api_url(&format!(
        "/api/manual-confirmations/{make}/{model}"
    )))
    .await
}

/// # Errors
/// Reports a missing session, a server rejection or a malformed response.
pub async fn moderate_manual_confirmation(
    camera: &looklab_schema::BodyId,
    key: looklab_schema::CapabilityKey,
    body: &[u8],
) -> Result<looklab_schema::ManualConfirmationSummary, String> {
    let token = webauthn::stored_token().await?;
    let path = api_url(&format!(
        "/api/manual-confirmations/{}/{}/moderate",
        camera.as_str(),
        key.as_str()
    ));
    let request = Request::post(&path)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {}", token.as_str()))
        .body(Some(JsValue::from(js_sys::Uint8Array::from(body))))
        .map_err(|error| error.to_string())?;
    let response = request
        .send()
        .await
        .map_err(|error| format!("{path}: {error}"))?;
    if webauthn::session_ended(response.status()) {
        return Err("Sign in again to continue reviewing.".to_owned());
    }
    if response.status() == 409 {
        let text = response.text().await.unwrap_or_default();
        let conflict = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .or_else(|| value.get("code"))
                    .and_then(|code| code.as_str())
                    .map(|code| code == "CONFLICT")
            })
            .unwrap_or(false);
        if conflict {
            return Err(
                "This control definition changed. Reload the camera page before recording a decision."
                    .to_owned(),
            );
        }
        return Err(format!("{path}: HTTP 409"));
    }
    if !response.ok() {
        return Err(format!("{path}: HTTP {}", response.status()));
    }
    response
        .json()
        .await
        .map_err(|error| format!("{path}: {error}"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ApiErrorCode {
    Conflict,
    CredentialBlocked,
    RateLimited,
    Forbidden,
    SchemaInvalid,
    SimulationTimeout,
    UnsupportedMediaType,
    Other(String),
}

impl ApiErrorCode {
    fn parse(value: &str) -> Self {
        match value {
            "CONFLICT" => Self::Conflict,
            "CREDENTIAL_BLOCKED" => Self::CredentialBlocked,
            "RATE_LIMITED" => Self::RateLimited,
            "FORBIDDEN" => Self::Forbidden,
            "SCHEMA_INVALID" => Self::SchemaInvalid,
            "SIMULATION_TIMEOUT" => Self::SimulationTimeout,
            "UNSUPPORTED_MEDIA_TYPE" => Self::UnsupportedMediaType,
            _ => Self::Other(value.to_owned()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ApiRejection {
    status: u16,
    code: Option<ApiErrorCode>,
    action: Option<String>,
}

impl ApiRejection {
    fn parse(status: u16, body: &str) -> Self {
        #[derive(Deserialize)]
        struct ErrorBody {
            error: Option<String>,
            action: Option<String>,
        }
        let body = serde_json::from_str::<ErrorBody>(body).ok();
        Self {
            status,
            code: body
                .as_ref()
                .and_then(|body| body.error.as_deref())
                .map(ApiErrorCode::parse),
            action: body.and_then(|body| body.action),
        }
    }

    fn message(&self, path: &str) -> String {
        match &self.code {
            Some(ApiErrorCode::Conflict) => format!(
                "{path}: the server rejected this as a conflict. Reload and check the existing entry before trying again."
            ),
            Some(ApiErrorCode::CredentialBlocked) => format!(
                "{path}: this profile cannot submit new contributions. Existing uploads can still be withdrawn from the status link."
            ),
            Some(ApiErrorCode::RateLimited) => {
                format!("{path}: too many requests. Wait a moment and try again.")
            }
            Some(ApiErrorCode::Forbidden) => {
                format!("{path}: this profile cannot do that.")
            }
            Some(ApiErrorCode::SchemaInvalid) => {
                format!("{path}: the server rejected the payload schema.")
            }
            Some(ApiErrorCode::SimulationTimeout) => format!(
                "{path}: the server could not check this profile in time. Try a smaller LUT grid."
            ),
            Some(ApiErrorCode::UnsupportedMediaType) => {
                format!("{path}: the server did not accept the request format.")
            }
            Some(ApiErrorCode::Other(code)) => match &self.action {
                Some(action) => format!("{path}: HTTP {} ({code}, {action})", self.status),
                None => format!("{path}: HTTP {} ({code})", self.status),
            },
            None => format!("{path}: HTTP {}", self.status),
        }
    }
}

fn api_rejection(path: &str, status: u16, body: &str) -> String {
    ApiRejection::parse(status, body).message(path)
}

async fn api_send_empty(path: &str, request: Request) -> Result<(), String> {
    let response = request
        .send()
        .await
        .map_err(|error| format!("{path}: {error}"))?;
    if !response.ok() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(api_rejection(path, status, &body));
    }
    Ok(())
}

/// # Errors
/// Reports a WebAuthn failure, an invalid tag list or a server rejection.
pub async fn confirm_proposal(
    session: crate::session::SessionContext,
    id: &ProposalRef,
    tags: &[LabeledTag],
) -> Result<looklab_schema::ProposalDetailView, String> {
    webauthn::require_signed_in(session).await?;
    let bytes = serde_json::to_vec(&ConfirmationSigningBody {
        proposal_id: id.as_str(),
        tags,
    })
    .map_err(|error| error.to_string())?;
    let signed = webauthn::authorized_json(RequestDomain::ProposalConfirmation, &bytes).await?;
    let path = api_url("/api/proposals/confirm");
    let request = signed
        .post(
            &path,
            &ConfirmRequest {
                nonce: &signed.nonce,
                session_signature: signed.session_signature,
                proposal_id: id.as_str(),
                tags,
            },
        )
        .await?;
    let proposal: ProposalView = api_send(&path, request).await?;
    Ok(looklab_schema::ProposalDetailView {
        proposal,
        confirmation: looklab_schema::ProposalConfirmation::CameraMenu,
    })
}

/// # Errors
/// Reports a WebAuthn failure, a closed proposal or a server rejection.
pub async fn proposer_thread(
    session: crate::session::SessionContext,
    id: &ProposalRef,
) -> Result<Vec<ProposalMessage>, String> {
    webauthn::require_signed_in(session).await?;
    let bytes = serde_json::to_vec(&ThreadSigningBody {
        proposal_id: id.as_str(),
    })
    .map_err(|error| error.to_string())?;
    let signed = webauthn::authorized_json(RequestDomain::ProposalThread, &bytes).await?;
    let path = api_url("/api/proposals/thread");
    let request = signed
        .post(
            &path,
            &ThreadRequest {
                nonce: &signed.nonce,
                session_signature: signed.session_signature,
                proposal_id: id.as_str(),
            },
        )
        .await?;
    let reply: ThreadReply = api_send(&path, request).await?;
    Ok(reply.messages)
}

/// # Errors
/// Reports a WebAuthn failure, a closed proposal or a server rejection.
pub async fn proposer_message(
    session: crate::session::SessionContext,
    id: &ProposalRef,
    body: &str,
) -> Result<(), String> {
    webauthn::require_signed_in(session).await?;
    let bytes = serde_json::to_vec(&ProposerMessageSigningBody {
        proposal_id: id.as_str(),
        body,
    })
    .map_err(|error| error.to_string())?;
    let signed = webauthn::authorized_json(RequestDomain::ProposalThread, &bytes).await?;
    let path = api_url("/api/proposals/message");
    let request = signed
        .post(
            &path,
            &ProposerMessageRequest {
                nonce: &signed.nonce,
                session_signature: signed.session_signature,
                proposal_id: id.as_str(),
                body,
            },
        )
        .await?;
    let _: serde_json::Value = api_send(&path, request).await?;
    Ok(())
}

#[derive(Serialize)]
struct FixtureUploadHeader<'a> {
    file: &'a str,
    sha256: looklab_schema::Sha256Hex,
    size: u64,
    pow: Vec<u64>,
    nonce: &'a str,
    session_signature: SessionSignature,
}

#[derive(Deserialize)]
struct FixtureUploadReply {
    source: String,
}

/// Returns the source string the uploaded file's donation cites.
///
/// # Errors
/// Reports a WebAuthn, proof-of-work, size or server failure.
pub async fn upload_fixture(
    session: crate::session::SessionContext,
    file: &FixtureFile,
) -> Result<String, String> {
    webauthn::require_signed_in(session).await?;
    let size = u64::try_from(file.bytes.len()).map_err(|_| "file is too large".to_owned())?;
    let upload = FixtureUpload {
        file: file.name.clone(),
        sha256: file.sha256,
        size,
    };
    upload.validate().map_err(|errors| {
        errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    let signing_bytes = serde_json::to_vec(&upload).map_err(|error| error.to_string())?;
    let signed = webauthn::authorized_json(RequestDomain::FixtureUpload, &signing_bytes).await?;
    let pow = solve_pow(
        signed.challenge,
        signed.pow.unwrap_or_else(default_parameters),
    )
    .await?;
    let header = serde_json::to_vec(&FixtureUploadHeader {
        file: &upload.file,
        sha256: upload.sha256,
        size: upload.size,
        pow,
        nonce: &signed.nonce,
        session_signature: signed.session_signature,
    })
    .map_err(|error| error.to_string())?;
    let framed = looklab_schema::frame_fixture_upload(&header, &file.bytes)
        .map_err(|error| error.to_string())?;
    let path = api_url("/api/fixtures/donate");
    let token = webauthn::stored_token().await?;
    let request = Request::post(&path)
        .header("Authorization", &format!("Bearer {}", token.as_str()))
        .header("Content-Type", "application/octet-stream")
        .body(Some(JsValue::from(js_sys::Uint8Array::from(
            framed.as_slice(),
        ))))
        .map_err(|error| error.to_string())?;
    let reply: FixtureUploadReply = api_send(&path, request).await?;
    Ok(reply.source)
}

/// # Errors
/// Reports a WebAuthn failure, proof-of-work failure or a server rejection.
pub async fn submit_lut_proposal(
    session: crate::session::SessionContext,
    kind: ProposalKind,
    payload: &str,
    fixtures: &[FixtureDonation],
    file: &crate::proposal_form::LutFileDraft,
) -> Result<Submitted, String> {
    let submission = looklab_wasm::ProposalSubmission {
        kind,
        payload,
        fixtures,
    };
    webauthn::require_signed_in(session).await?;
    let bytes =
        looklab_wasm::proposal_signing_bytes(&submission).map_err(|error| error.to_string())?;
    let signed = webauthn::authorized_json(RequestDomain::Proposal, &bytes).await?;
    let pow = solve_pow(
        signed.challenge,
        signed.pow.unwrap_or_else(default_parameters),
    )
    .await?;
    let framed = looklab_wasm::lut_proposal_request_bytes(
        &submission,
        &pow,
        &SessionFields {
            nonce: &signed.nonce,
            session_signature: signed.session_signature,
        },
        &file.bytes,
    )
    .map_err(|error| error.to_string())?;
    let path = api_url("/api/proposals/lut");
    let token = webauthn::stored_token().await?;
    let request = Request::post(&path)
        .header("Authorization", &format!("Bearer {}", token.as_str()))
        .header("Content-Type", "application/octet-stream")
        .body(Some(JsValue::from(js_sys::Uint8Array::from(
            framed.as_slice(),
        ))))
        .map_err(|error| error.to_string())?;
    api_send(&path, request).await
}

/// # Errors
/// Reports a WebAuthn failure, proof-of-work failure or a server rejection.
pub async fn submit_proposal(
    session: crate::session::SessionContext,
    kind: ProposalKind,
    payload: &str,
    fixtures: &[FixtureDonation],
) -> Result<Submitted, String> {
    let submission = looklab_wasm::ProposalSubmission {
        kind,
        payload,
        fixtures,
    };
    webauthn::require_signed_in(session).await?;
    let bytes =
        looklab_wasm::proposal_signing_bytes(&submission).map_err(|error| error.to_string())?;
    let signed = webauthn::authorized_json(RequestDomain::Proposal, &bytes).await?;
    let pow = solve_pow(
        signed.challenge,
        signed.pow.unwrap_or_else(default_parameters),
    )
    .await?;
    let body = looklab_wasm::proposal_request_bytes(
        &submission,
        &pow,
        &SessionFields {
            nonce: &signed.nonce,
            session_signature: signed.session_signature,
        },
    )
    .map_err(|error| error.to_string())?;
    let text = std::str::from_utf8(&body).map_err(|error| error.to_string())?;
    let path = api_url("/api/proposals");
    let token = webauthn::stored_token().await?;
    let request = Request::post(&path)
        .header("Authorization", &format!("Bearer {}", token.as_str()))
        .header("Content-Type", "application/json")
        .body(Some(JsValue::from_str(text)))
        .map_err(|error| error.to_string())?;
    api_send(&path, request).await
}

#[derive(Deserialize)]
struct EmptyReply {}

pub(crate) fn default_parameters() -> PowParameters {
    let defaults = default_pow();
    PowParameters {
        memory_kib: defaults.memory_kib,
        iterations: defaults.iterations,
        difficulty_bits_per_image: defaults.difficulty_bits_per_image,
    }
}

pub(crate) async fn solve_pow(
    challenge: [u8; 32],
    params: PowParameters,
) -> Result<Vec<u64>, String> {
    let request = solve_pow_request(
        challenge,
        1,
        PowParamsSpec {
            memory_kib: params.memory_kib,
            iterations: params.iterations,
            difficulty_bits_per_image: params.difficulty_bits_per_image,
        },
        0,
    )
    .map_err(|error| error.to_string())?;
    let mut worker = worker::PrepWorker::spawn()?;
    let reply = worker
        .call(module_fn_id(ModuleFunction::SolvePow), request)
        .await;
    worker.terminate();
    let reply = reply.map_err(|error| error.message())?;
    Ok(decode_pow_reply(&reply.bytes)
        .map_err(|error| error.to_string())?
        .solutions
        .to_vec())
}

async fn api_send<T: DeserializeOwned>(path: &str, request: Request) -> Result<T, String> {
    let response = request
        .send()
        .await
        .map_err(|error| format!("{path}: {error}"))?;
    if !response.ok() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(api_rejection(path, status, &body));
    }
    response
        .json()
        .await
        .map_err(|error| format!("{path}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_conditional_version_still_requires_confirmation() {
        let firmware = FirmwareId::parse("fujifilm/x-m1@1:1.0").unwrap();
        let target = looklab_schema::FamilyTargetId {
            family: LookId::new("provia").unwrap(),
            version: TargetVersion::new(1).unwrap(),
        };
        let mut params = looklab_schema::MatchRealizationParams {
            format: looklab_schema::MatchParamsFormat::V1,
            realization: looklab_schema::BodyRealizationVersionId {
                realization: BodyRealizationId {
                    body: firmware.body.clone(),
                    epoch: firmware.epoch,
                    native_sim: SimKey::new("provia").unwrap(),
                },
                target: target.clone(),
                version: looklab_schema::RealizationVersion::new(1).unwrap(),
            },
            family: target,
            version: 1,
            control_response_version: 1,
            clip_k: 0.03,
            firmware: vec![looklab_schema::FirmwareOffset {
                firmware: firmware.clone(),
                t_shift: 0.0,
                log_g_shift: 0.0,
                state: None,
            }],
            firmware_not_estimated: Vec::new(),
            firmware_binding: None,
        };
        let mut legacy = BundleModes::default();
        legacy.add_firmware(params.clone());
        assert!(!legacy.needs_firmware_choice());
        params.firmware_binding = Some(looklab_schema::FirmwareBinding {
            owner: looklab_schema::FirmwareOwner::ConditionalRealization,
            reference: Some(firmware.clone()),
        });
        params.validate().unwrap();
        let mut bound = BundleModes::default();
        bound.add_firmware(params);
        assert_eq!(bound.firmware, vec![firmware]);
        assert!(bound.needs_firmware_choice());
    }

    #[test]
    fn a_single_measured_version_is_asked_only_when_a_checked_result_exists() {
        let mut modes = BundleModes {
            firmware: vec![FirmwareId::parse("fujifilm/x-m1@1:1.00").unwrap()],
            ..BundleModes::default()
        };
        assert!(!modes.needs_firmware_choice());
        modes.qualified = true;
        assert!(modes.needs_firmware_choice());
        modes.firmware.clear();
        assert!(!modes.needs_firmware_choice());
    }

    #[test]
    fn decodes_numerical_progress_wait() {
        let wait = serde_json::from_str::<ContributionWait>(
            r#"{"reason":"numerical_progress","message":"The fit could not finish with the current measurements."}"#,
        )
        .unwrap();
        let ContributionWait::NumericalProgress { message } = wait else {
            panic!("expected a numerical-progress wait");
        };
        assert_eq!(
            message,
            "The fit could not finish with the current measurements."
        );
    }

    #[test]
    fn decodes_blockers_with_nullable_camera_and_look() {
        let queue: ReviewQueue = serde_json::from_str(
            r#"{"proposals":[],"numerical_blockers":[
                {"kind":"calibration","scope":"calibration-scope","body":"fujifilm/x-t5","look":null,"blocked_at":1700000000,"input_digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","failure":null,"added_evidence":[],"message":"Calibration has not finished."},
                {"kind":"family","scope":"classic-chrome","body":null,"look":"classic-chrome","blocked_at":1700000001,"input_digest":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","failure":null,"added_evidence":[],"message":"The Look fit has not finished."}
            ]}"#,
        )
        .unwrap();
        let [calibration, family] = queue.numerical_blockers.as_slice() else {
            panic!("expected both blockers");
        };
        assert_eq!(calibration.kind, NumericalBlockerKind::Calibration);
        assert_eq!(calibration.body.as_ref().unwrap().as_str(), "fujifilm/x-t5");
        assert_eq!(calibration.look, None);
        assert_eq!(family.kind, NumericalBlockerKind::Family);
        assert_eq!(family.body, None);
        assert_eq!(family.look.as_ref().unwrap().as_str(), "classic-chrome");
        assert_eq!(family.blocked_at.unix_seconds(), 1_700_000_001);
    }
}
