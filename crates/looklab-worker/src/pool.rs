// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use looklab_color::Mat3;
use looklab_fit::ExposureModeId;
use looklab_model::LookInput;
use looklab_model::realization::{ControlValue, Settings};
use looklab_samples::{OutputSpace, SampleFlags, SampleSet};
use looklab_schema::{
    Affects, BodyRealizationId, CellId, ContributionRef, Control, ControlDefault, ControlEpochId,
    ControlKey, ControlSchema, ControlType, DependencyGeneration, DependencyKind, DependencyRef,
    DependencyTarget, FirmwareId, IdentityResolutionRef, ImageRef, LookId, OutputEncoding,
    ProfileId, PublishedSchemaSnapshot, ReportScope, RootAdmissionRef, ScalarValue,
    SettingCombination, SettingValue, Sha256Hex, SimKey, StandingRef, SupportedMask, Tolerated,
    WbModeKey,
};
use looklab_server::admin::ActiveRootAdmission;
use looklab_server::model_store;
use looklab_trust::{
    CredentialId as TrustCredentialId, EffectiveContributorId, Region, RegionCoverage, SerialLink,
    Standing, TrustParams, resolve_effective_contributors,
};
use looklab_upload::{BodyId, CommunitySnapshotVersion, LookSlug};
use looklab_upload::{CaptureMonth, ManifestMetadata};
use looklab_upload::{ControlSettings, SettingSource};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

use crate::body::{BodyResources, BodyTransforms, DataDir, TransformDir, epoch_for};
use crate::clock::now_unix;
use crate::config::WorkerConfig;
use crate::db::{self, ContributionRow, CredentialInfo, ImageId, ImageOutcome, ImageRow};
use crate::error::{Result, WorkerError};
use crate::meta;

const EXPOSURE_MIN: f64 = looklab_trust::EXPOSURE_MIN;
const EXPOSURE_MAX: f64 = looklab_trust::EXPOSURE_MAX;

/// Which fit stage an image's evidence belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceRole {
    /// Native evidence; may enter the native stage and qualified weights.
    Native,
    /// Recipe evidence; enters only the recipe stage, never a Look target.
    Recipe,
}

/// The settings and sample domain a caller wants from a realization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvidenceScope {
    /// Ordinary eligibility for both stages of a seed cohort fit.
    Seed,
    /// The exact report scope, supported cell mask and candidate physical pins.
    Qualified {
        report: ReportScope,
        mask: SupportedMask,
        pinned: crate::assessment::PinnedModes,
    },
    /// Every eligible observation, for diagnostics and experimental realizations.
    Experimental,
}

impl EvidenceScope {
    fn includes(
        &self,
        epoch: &looklab_schema::Epoch,
        family: &LookId,
        body: &BodyId,
        physical: Option<&PhysicalContext>,
        settings: &Settings,
    ) -> bool {
        match self {
            Self::Experimental | Self::Seed => true,
            Self::Qualified { report, pinned, .. } => {
                !report.points.is_empty()
                    && report.assessed_bodies.contains(body)
                    && report.points.iter().any(|point| {
                        point_matches(
                            point,
                            report.defaults_assessed,
                            epoch,
                            family,
                            pinned,
                            physical,
                            settings,
                        )
                    })
            }
        }
    }

    fn admits_sample(&self, input: &LookInput, output: OutputSpace) -> bool {
        match self {
            Self::Experimental | Self::Seed => true,
            Self::Qualified { report, mask, .. } => {
                encoding_matches(report.output_encoding, output)
                    && CellId::new(format!("cell-{}", looklab_fit::model_error::cell(input)))
                        .is_ok_and(|cell| mask.contains(&cell))
            }
        }
    }
}

fn encoding_matches(encoding: OutputEncoding, output: OutputSpace) -> bool {
    matches!(
        (encoding, output),
        (OutputEncoding::Srgb, OutputSpace::Srgb)
            | (OutputEncoding::AdobeRgb, OutputSpace::AdobeRgb)
    )
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EvidenceBlocker {
    /// A spatial control has no value and no schema default.
    MissingSetting { control: ControlKey },
    /// A spatial control is not at a schema-listed tolerated value.
    SpatialNotTolerated { control: ControlKey },
    /// The contribution names a control the current epoch does not define.
    UnknownControl { control: ControlKey },
    /// The settings are outside the scope the caller selected.
    OutOfScope,
    /// No sample lies in the selected supported cells.
    NoAdmittedSamples,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvidenceEligibility {
    Eligible,
    Ineligible(Vec<EvidenceBlocker>),
}

impl EvidenceEligibility {
    pub fn is_eligible(&self) -> bool {
        matches!(self, Self::Eligible)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalContext {
    pub firmware: FirmwareId,
    pub wb_mode: WbModeKey,
}

/// The sanitized capture context a contribution records; unknown stays unknown.
pub fn physical_context(image: &PoolImage) -> Option<PhysicalContext> {
    physical_context_from_meta(&image.contribution, image.epoch, &image.image.meta_json)
}

pub(crate) fn physical_context_from_meta(
    contribution: &ContributionRow,
    epoch: u32,
    meta_json: &str,
) -> Option<PhysicalContext> {
    let version = contribution.firmware.parse().ok()?;
    let firmware = FirmwareId {
        body: contribution.body.clone(),
        epoch: ControlEpochId::new(epoch),
        version,
    };
    let meta: ManifestMetadata = serde_json::from_str(meta_json).ok()?;
    let mode = meta.look?.white_balance?;
    let value = serde_json::to_value(mode.value).ok()?;
    let wb_mode = WbModeKey::new(value.as_str()?.to_owned()).ok()?;
    Some(PhysicalContext { firmware, wb_mode })
}

#[derive(Debug, Clone)]
pub struct PoolImage {
    pub image: ImageRow,
    pub contribution: ContributionRow,
    pub credential: CredentialInfo,
    pub contributor: EffectiveContributorId,
    pub samples: Arc<SampleSet>,
    pub transform: Mat3,
    pub realization: BodyRealizationId,
    pub physical: Option<PhysicalContext>,
    pub epoch: u32,
    pub settings: Settings,
    /// Which controls came from the file and which the contributor entered.
    pub setting_source: BTreeMap<ControlKey, SettingSource>,
    pub exposure_mode: ExposureModeId,
    pub outcome: Option<ImageOutcome>,
    pub capture: looklab_trust::CaptureTuple,
    /// `None` when the scope admits no sample.
    pub coverage: Option<RegionCoverage>,
    /// `(s, hue, √C)` per admitted sample.
    pub axes: Arc<Vec<(f64, f64, f64)>>,
    /// One entry per sample; only admitted samples enter fits and evidence.
    pub admitted: Arc<Vec<bool>>,
    pub clip_fraction: f64,
    pub role: EvidenceRole,
    pub eligibility: EvidenceEligibility,
}

impl PoolImage {
    pub fn is_eligible(&self) -> bool {
        self.eligibility.is_eligible()
    }

    pub fn capture_id(&self) -> looklab_fit::CaptureId {
        match self.samples.header().rerender_group {
            Some(group) => looklab_fit::CaptureId::Rerender {
                credential: *uuid::Uuid::parse_str(self.credential.id.as_str())
                    .expect("stored credential UUID")
                    .as_bytes(),
                group: *group.as_bytes(),
            },
            None => looklab_fit::CaptureId::Image(self.image.id.uuid_bytes()),
        }
    }
}

pub(crate) use model_store::HoldoutUnit;

#[derive(Default)]
pub(crate) struct HoldoutIdentity(model_store::HoldoutIdentity);

impl HoldoutIdentity {
    pub(crate) async fn load(conn: &mut SqliteConnection) -> Result<Self> {
        Ok(Self(model_store::HoldoutIdentity::load(conn).await?))
    }

    pub(crate) fn unit(&self, image: &PoolImage) -> Result<HoldoutUnit> {
        Ok(self.0.stored_unit(
            image.credential.trust,
            &image.contribution.body,
            &image.image.meta_json,
        )?)
    }

    #[cfg(test)]
    pub(crate) fn stored_unit(
        &self,
        credential: TrustCredentialId,
        body: &BodyId,
        meta: &str,
    ) -> Result<HoldoutUnit> {
        Ok(self.0.stored_unit(credential, body, meta)?)
    }

    pub(crate) async fn read_images(
        &self,
        conn: &mut SqliteConnection,
        body: &BodyId,
        images: &BTreeSet<ImageRef>,
    ) -> Result<BTreeMap<ImageRef, (HoldoutUnit, model_store::EvidenceGroupId)>> {
        Ok(self.0.read_images(conn, body, images).await?)
    }
}

/// Which stage's rows a dependency set covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceStage {
    /// Native rows only.
    Native,
    /// Native and recipe rows.
    Published,
}

fn observed_with_evidence(kind: DependencyKind) -> bool {
    matches!(
        kind,
        DependencyKind::Contribution
            | DependencyKind::Image
            | DependencyKind::RootAdmission
            | DependencyKind::Transform
            | DependencyKind::Profile
            | DependencyKind::Schema
            | DependencyKind::IdentityResolution
            | DependencyKind::Standing
            | DependencyKind::RootWeighting
    )
}

/// The dependency refs of one stage's eligible rows and shared pins.
pub fn stage_dependencies<'a>(
    pools: impl IntoIterator<Item = &'a LookPool>,
    stage: EvidenceStage,
) -> Vec<DependencyRef> {
    let mut dependencies = Vec::new();
    for pool in pools {
        dependencies.push(DependencyRef::required(
            DependencyKind::Schema,
            DependencyTarget::published_schema(&PublishedSchemaSnapshot::new(
                pool.body.clone(),
                pool.observation.snapshot_version.get(),
            )),
        ));
        dependencies.push(DependencyRef::required(
            DependencyKind::Transform,
            DependencyTarget::transform(&pool.body, pool.transforms.version()),
        ));
        dependencies.extend(
            pool.observation
                .dependencies
                .iter()
                .filter(|entry| entry.dependency.kind == DependencyKind::Profile)
                .map(|entry| entry.dependency.clone()),
        );
        dependencies.push(DependencyRef::required(
            DependencyKind::RootWeighting,
            DependencyTarget::root_weighting_global(),
        ));
        if let Ok(family) = LookId::new(pool.look.as_str()) {
            dependencies.push(DependencyRef::required(
                DependencyKind::RootWeighting,
                DependencyTarget::root_weighting_family(&family),
            ));
        }
        dependencies.push(DependencyRef::required(
            DependencyKind::RootWeighting,
            DependencyTarget::root_weighting_body(&pool.body),
        ));
        for image in &pool.images {
            if !image.is_eligible()
                || (stage == EvidenceStage::Native && image.role != EvidenceRole::Native)
            {
                continue;
            }
            if let Ok(id) = ContributionRef::new(image.contribution.id.as_str()) {
                dependencies.push(DependencyRef::required(
                    DependencyKind::Contribution,
                    DependencyTarget::contribution(&id),
                ));
            }
            if let Ok(id) = ImageRef::new(image.image.id.as_str()) {
                dependencies.push(DependencyRef::required(
                    DependencyKind::Image,
                    DependencyTarget::image(&id),
                ));
            }
            if let Ok(id) = StandingRef::new(image.credential.id.as_str()) {
                dependencies.push(DependencyRef::required(
                    DependencyKind::Standing,
                    DependencyTarget::standing(&id),
                ));
            }
            if let Ok(id) = IdentityResolutionRef::new(image.credential.id.as_str()) {
                dependencies.push(DependencyRef::required(
                    DependencyKind::IdentityResolution,
                    DependencyTarget::identity_resolution(&id),
                ));
            }
        }
    }
    dependencies.sort();
    dependencies.dedup();
    dependencies
}

/// The metadata rows and dependency generations read with one pool's evidence.
#[derive(Clone)]
pub struct EvidenceObservation {
    pub snapshot_version: CommunitySnapshotVersion,
    pub dependencies: Vec<DependencyGeneration>,
    pub root_admissions: Vec<ActiveRootAdmission>,
    /// Serial links of deferred monochrome contributions on the same body.
    pub identity_links: Vec<(TrustCredentialId, looklab_meta::SerialHmac)>,
    pub native_contributors: BTreeMap<TrustCredentialId, EffectiveContributorId>,
    pub published_contributors: BTreeMap<TrustCredentialId, EffectiveContributorId>,
}

impl std::fmt::Debug for EvidenceObservation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EvidenceObservation")
            .field("snapshot_version", &self.snapshot_version)
            .field("dependencies", &self.dependencies)
            .field("root_admissions", &self.root_admissions)
            .field("identity_links", &self.identity_links.len())
            .field("native_contributors", &self.native_contributors)
            .field("published_contributors", &self.published_contributors)
            .finish()
    }
}

impl EvidenceObservation {
    /// Rejects a dependency or admission read at two different generations.
    pub fn merge<'a>(observations: impl IntoIterator<Item = &'a Self>) -> Result<Self> {
        let mut merged: Option<Self> = None;
        for observation in observations {
            match &mut merged {
                None => merged = Some(observation.clone()),
                Some(merged) => {
                    if merged.snapshot_version != observation.snapshot_version {
                        return Err(WorkerError::Data(
                            "evidence pools were read from different schema snapshots".to_owned(),
                        ));
                    }
                    for entry in &observation.dependencies {
                        match merged
                            .dependencies
                            .iter()
                            .find(|known| known.dependency == entry.dependency)
                        {
                            Some(known) if known.generation != entry.generation => {
                                return Err(WorkerError::Data(format!(
                                    "evidence pools observed conflicting generations for {} {}",
                                    entry.dependency.kind.as_str(),
                                    entry.dependency.target
                                )));
                            }
                            Some(_) => {}
                            None => merged.dependencies.push(entry.clone()),
                        }
                    }
                    for admission in &observation.root_admissions {
                        match merged
                            .root_admissions
                            .iter()
                            .find(|known| known.id == admission.id)
                        {
                            Some(known) if known != admission => {
                                return Err(WorkerError::Data(format!(
                                    "evidence pools observed conflicting root admission {}",
                                    admission.id.as_str()
                                )));
                            }
                            Some(_) => {}
                            None => merged.root_admissions.push(admission.clone()),
                        }
                    }
                    for link in &observation.identity_links {
                        if !merged.identity_links.contains(link) {
                            merged.identity_links.push(*link);
                        }
                    }
                    merge_contributors(
                        &mut merged.native_contributors,
                        &observation.native_contributors,
                    )?;
                    merge_contributors(
                        &mut merged.published_contributors,
                        &observation.published_contributors,
                    )?;
                }
            }
        }
        let mut merged = merged.unwrap_or(Self {
            snapshot_version: CommunitySnapshotVersion::new(0),
            dependencies: Vec::new(),
            root_admissions: Vec::new(),
            identity_links: Vec::new(),
            native_contributors: BTreeMap::new(),
            published_contributors: BTreeMap::new(),
        });
        merged.dependencies.sort_by(|left, right| {
            (&left.dependency.kind, &left.dependency.target)
                .cmp(&(&right.dependency.kind, &right.dependency.target))
        });
        merged.root_admissions.sort_by(|left, right| {
            (&left.admitted_at, &left.id).cmp(&(&right.admitted_at, &right.id))
        });
        Ok(merged)
    }

    /// The observed generation of every requested dependency.
    pub fn snapshot_for(
        &self,
        dependencies: &[DependencyRef],
    ) -> Result<Vec<DependencyGeneration>> {
        let mut snapshot = Vec::new();
        for dependency in dependencies {
            let Some(entry) = self
                .dependencies
                .iter()
                .find(|entry| entry.dependency == *dependency)
            else {
                return Err(WorkerError::Data(format!(
                    "dependency {} {} was not observed with the evidence",
                    dependency.kind.as_str(),
                    dependency.target
                )));
            };
            if !snapshot
                .iter()
                .any(|known: &DependencyGeneration| known.dependency == *dependency)
            {
                snapshot.push(entry.clone());
            }
        }
        Ok(snapshot)
    }

    pub fn dependency_refs(&self) -> Vec<DependencyRef> {
        self.dependencies
            .iter()
            .map(|entry| entry.dependency.clone())
            .collect()
    }

    pub fn contributor(
        &self,
        stage: EvidenceStage,
        credential: TrustCredentialId,
    ) -> EffectiveContributorId {
        let map = match stage {
            EvidenceStage::Native => &self.native_contributors,
            EvidenceStage::Published => &self.published_contributors,
        };
        map.get(&credential)
            .copied()
            .unwrap_or_else(|| EffectiveContributorId::from(credential))
    }
}

fn merge_contributors(
    merged: &mut BTreeMap<TrustCredentialId, EffectiveContributorId>,
    observed: &BTreeMap<TrustCredentialId, EffectiveContributorId>,
) -> Result<()> {
    for (credential, contributor) in observed {
        match merged.get(credential) {
            Some(known) if known != contributor => {
                return Err(WorkerError::Data(
                    "evidence pools observed conflicting contributor identities".to_owned(),
                ));
            }
            Some(_) => {}
            None => {
                merged.insert(*credential, *contributor);
            }
        }
    }
    Ok(())
}

/// Registers and snapshots refs the pool does not read, in one short transaction.
pub async fn complete_observation(
    db_pool: &SqlitePool,
    observation: &mut EvidenceObservation,
    dependencies: &[DependencyRef],
) -> Result<()> {
    let mut missing = Vec::new();
    for dependency in dependencies {
        if observation
            .dependencies
            .iter()
            .any(|entry| entry.dependency == *dependency)
        {
            continue;
        }
        if observed_with_evidence(dependency.kind) {
            return Err(WorkerError::Data(format!(
                "dependency {} {} was not observed with the evidence",
                dependency.kind.as_str(),
                dependency.target
            )));
        }
        missing.push(dependency.clone());
    }
    if missing.is_empty() {
        return Ok(());
    }
    let mut tx = model_store::begin_immediate(db_pool).await?;
    let captured = model_store::observe_dependency_snapshot(&mut tx, &missing, now_unix()).await?;
    tx.commit().await?;
    for entry in captured {
        let known = observation
            .dependencies
            .iter()
            .find(|known| known.dependency == entry.dependency)
            .map(|known| known.generation);
        match known {
            Some(generation) if generation != entry.generation => {
                return Err(WorkerError::Data(format!(
                    "observation conflicts with the current generation for {} {}",
                    entry.dependency.kind.as_str(),
                    entry.dependency.target
                )));
            }
            Some(_) => {}
            None => observation.dependencies.push(entry),
        }
    }
    observation.dependencies.sort_by(|left, right| {
        (&left.dependency.kind, &left.dependency.target)
            .cmp(&(&right.dependency.kind, &right.dependency.target))
    });
    Ok(())
}

/// One body's evidence for one native family and one realization.
#[derive(Debug, Clone)]
pub struct LookPool {
    pub body: BodyId,
    pub look: LookSlug,
    pub realization: BodyRealizationId,
    pub resources: BodyResources,
    pub transforms: BodyTransforms,
    pub images: Vec<PoolImage>,
    pub(crate) charts: Arc<[ChartAnchor]>,
    /// The community snapshot the schemas were read from.
    pub snapshot_version: CommunitySnapshotVersion,
    /// The data root those schemas came from.
    pub data: DataDir,
    /// The metadata rows and dependency generations read with the evidence.
    pub observation: EvidenceObservation,
    pub(crate) consistency_snapshot: Option<ConsistencySnapshot>,
}

#[derive(Debug, Clone)]
pub(crate) struct ChartAnchor {
    pub(crate) session: looklab_body::ChartSession,
    pub(crate) image: ImageRef,
    pub(crate) samples_hash: Sha256Hex,
    pub(crate) group: model_store::EvidenceGroupId,
    pub(crate) contribution: ContributionRef,
    pub(crate) standing: StandingRef,
    pub(crate) admission: Option<RootAdmissionRef>,
    credential: TrustCredentialId,
    capture_month: Option<CaptureMonth>,
}

impl ChartAnchor {
    pub(crate) fn holdout_unit(&self, identity: &HoldoutIdentity, body: &BodyId) -> HoldoutUnit {
        identity
            .0
            .unit_for(self.credential, body, self.capture_month)
    }
}

#[derive(Clone, Copy)]
enum ChartWait {
    Eligibility,
    Illuminant,
    Reference,
}

impl ChartWait {
    const fn code(self) -> &'static str {
        match self {
            Self::Eligibility => "chart_waiting_for_calibration_eligibility",
            Self::Illuminant => "chart_waiting_for_as_shot_illuminant",
            Self::Reference => "chart_waiting_for_colorchecker24_reference",
        }
    }
}

fn chart_session(
    bytes: &[u8],
    meta: &str,
    transforms: &BodyTransforms,
    weight: f64,
) -> Result<std::result::Result<looklab_body::ChartSession, ChartWait>> {
    let table = looklab_samples::decode_patch_table(bytes)?;
    let Some(meta) = serde_json::from_str::<ManifestMetadata>(meta)
        .ok()
        .filter(|meta| meta.validate().is_ok())
    else {
        return Ok(Err(ChartWait::Illuminant));
    };
    let Some(cct) = meta
        .as_shot_wb
        .and_then(|wb| transforms.chart_cct([wb.r, wb.g, wb.b]))
    else {
        return Ok(Err(ChartWait::Illuminant));
    };
    let reference = looklab_body::ChartReference::colorchecker24(cct);
    if table.rows().len() != reference.len()
        || table
            .rows()
            .iter()
            .enumerate()
            .any(|(index, row)| usize::from(row.id.get()) != index)
    {
        return Ok(Err(ChartWait::Reference));
    }
    Ok(Ok(looklab_body::ChartSession::from_patch_table(
        &table, cct, reference, weight, true,
    )?))
}

impl LookPool {
    pub fn image_index(&self, id: &ImageId) -> Option<usize> {
        self.images.iter().position(|image| &image.image.id == id)
    }

    pub fn contribution_ids(&self) -> Vec<looklab_server::ContributionId> {
        let mut ids: Vec<_> = self
            .images
            .iter()
            .map(|image| image.contribution.id.clone())
            .collect();
        ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        ids.dedup();
        ids
    }

    /// The realization's epoch and native sim, which key its control-response model.
    pub fn epoch_and_sim(&self) -> (u32, SimKey) {
        (
            self.realization.epoch.get(),
            self.realization.native_sim.clone(),
        )
    }
}

fn family_id(look: &LookSlug) -> Result<LookId> {
    LookId::new(look.as_str())
        .map_err(|_| WorkerError::Data(format!("look `{look}` is not a schema family id")))
}

/// The native family a contribution's source sim maps to; a recipe's target Look is metadata.
pub fn realization_scope(
    resources: &BodyResources,
    contribution: &ContributionRow,
) -> Result<Option<(BodyRealizationId, LookSlug)>> {
    let epoch = epoch_for(&resources.schema, &contribution.firmware)?;
    let Ok(sim) = SimKey::new(&contribution.sim_key) else {
        return Ok(None);
    };
    let Some(native) = epoch.native_sims.iter().find(|native| native.key == sim) else {
        return Ok(None);
    };
    let look = LookSlug::new(native.look.as_str()).map_err(|_| {
        WorkerError::Data(format!(
            "native sim `{}` has an invalid Look `{}`",
            sim.as_str(),
            native.look.as_str()
        ))
    })?;
    Ok(Some((
        BodyRealizationId {
            body: contribution.body.clone(),
            epoch: ControlEpochId::new(epoch.id),
            native_sim: sim,
        },
        look,
    )))
}

fn is_colour_contribution(contribution: &ContributionRow) -> bool {
    matches!(
        contribution.status,
        db::ContributionStatus::Pending | db::ContributionStatus::Accepted
    ) && contribution.intent != db::ContributionIntent::Card
        && contribution.render_class == looklab_upload::RenderClass::Colour
}

pub async fn realizations_for_body(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    body: &BodyId,
) -> Result<Vec<BodyRealizationId>> {
    let resources = crate::body::published_data_dir(db_pool, config)
        .await?
        .load(body)?;
    let rows = db::body_pool(db_pool, body).await?;
    let mut realizations = BTreeSet::new();
    for (contribution, _) in rows {
        if contribution.body != *body || !is_colour_contribution(&contribution) {
            continue;
        }
        let Some((realization, _)) = realization_scope(&resources, &contribution)? else {
            continue;
        };
        realizations.insert(realization);
    }
    Ok(realizations.into_iter().collect())
}

pub async fn looks_for_realization(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    body: &BodyId,
    realization: &BodyRealizationId,
) -> Result<Vec<LookSlug>> {
    let resources = crate::body::published_data_dir(db_pool, config)
        .await?
        .load(body)?;
    let rows = db::body_pool(db_pool, body).await?;
    let mut looks = Vec::new();
    for (contribution, images) in rows {
        if images.is_empty() || contribution.body != *body || !is_colour_contribution(&contribution)
        {
            continue;
        }
        let Some((resolved, look)) = realization_scope(&resources, &contribution)? else {
            continue;
        };
        if resolved != *realization {
            continue;
        }
        looks.push(look);
    }
    looks.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    looks.dedup();
    Ok(looks)
}

struct ObservedPool {
    contributions: Vec<(ContributionRow, Vec<ImageRow>)>,
    credentials: HashMap<looklab_server::CredentialId, CredentialInfo>,
    observation: EvidenceObservation,
}

/// Private, exact experimental input identity. Raw inventory and join keys never
/// leave the capture; only the digest and query scope survive the scoring pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConsistencySnapshot {
    pub(crate) digest: Sha256Hex,
    body: BodyId,
    look: LookSlug,
    realization: BodyRealizationId,
    published_identity: Option<(u64, String)>,
    source_digest: Sha256Hex,
}

struct CapturedPool {
    data: DataDir,
    resources: BodyResources,
    transforms: BodyTransforms,
    observed: ObservedPool,
    consistency_snapshot: Option<ConsistencySnapshot>,
}

/// Stream framed JSON records straight into SHA-256 instead of copying metadata
/// (or retaining a serialized inventory containing private serial join keys).
struct SnapshotHasher(Sha256);

impl std::io::Write for SnapshotHasher {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl SnapshotHasher {
    fn record(&mut self, value: &impl serde::Serialize) -> Result<()> {
        serde_json::to_writer(&mut *self, value)?;
        self.0.update(b"\n");
        Ok(())
    }

    fn finish(self) -> Sha256Hex {
        Sha256Hex::from_bytes(self.0.finalize().into())
    }
}

fn hash_inventory(hasher: &mut SnapshotHasher, observed: &ObservedPool) -> Result<()> {
    let mut contributions: Vec<_> = observed.contributions.iter().collect();
    contributions.sort_unstable_by(|(left, _), (right, _)| left.id.cmp(&right.id));
    for (row, images) in contributions {
        hasher.record(&(
            "contribution",
            row.id.as_str(),
            row.credential.as_str(),
            row.kind,
            row.intent.as_str(),
            row.target_look.as_ref(),
            &row.body,
            &row.firmware,
            &row.sim_key,
            &row.settings,
            row.render_class,
            row.deferred_until,
            row.community_snapshot_version,
            row.serial_hmac.as_ref(),
            row.status.as_str(),
            row.created_at,
        ))?;
        let credential = &observed.credentials[&row.credential];
        hasher.record(&(
            "credential",
            credential.id.as_str(),
            credential.trust,
            credential.tier,
            credential.reputation.value().to_bits(),
            credential.scope.as_ref(),
        ))?;
        let mut images: Vec<_> = images.iter().collect();
        images.sort_unstable_by_key(|row| row.id);
        for row in images {
            hasher.record(&(
                "image",
                row.id.as_str(),
                row.contribution.as_str(),
                &row.samples_hash,
                row.n_samples,
                &row.meta_json,
                row.duplicate_of,
                row.status.map(ImageOutcome::as_str),
            ))?;
        }
    }
    let observation = &observed.observation;
    let mut links: Vec<_> = observation.identity_links.iter().collect();
    links.sort_unstable_by(|left, right| {
        (&left.0, left.1.as_bytes()).cmp(&(&right.0, right.1.as_bytes()))
    });
    for (credential, hmac) in links {
        hasher.record(&("serial_link", credential, hmac.as_bytes()))?;
    }
    for admission in &observation.root_admissions {
        hasher.record(&(
            "root_admission",
            admission.id.as_str(),
            admission.contribution.as_str(),
            &admission.scope,
            admission.admitted_at,
        ))?;
    }
    hasher.record(&("dependencies", &observation.dependencies))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn observe(
    conn: &mut SqliteConnection,
    body: &BodyId,
    look: &LookSlug,
    realization: &BodyRealizationId,
    resources: &BodyResources,
    transforms_version: u32,
    profile: Option<&ProfileId>,
    snapshot_version: u64,
) -> Result<ObservedPool> {
    let rows = db::body_pool_conn(conn, body).await?;
    let mut contributions = Vec::new();
    for (contribution, images) in rows {
        if contribution.body != *body || !is_colour_contribution(&contribution) || images.is_empty()
        {
            continue;
        }
        let Some((resolved, family)) = realization_scope(resources, &contribution)? else {
            continue;
        };
        if resolved != *realization || &family != look {
            continue;
        }
        contributions.push((contribution, images));
    }
    let mut identity_links = Vec::new();
    for (credential, hmac) in db::deferred_serial_links_conn(conn, body, now_unix()).await? {
        identity_links.push((
            looklab_server::admin::trust_id(&credential).map_err(WorkerError::Admin)?,
            hmac,
        ));
    }
    let mut credentials: HashMap<looklab_server::CredentialId, CredentialInfo> = HashMap::new();
    for (contribution, _) in &contributions {
        if !credentials.contains_key(&contribution.credential) {
            let info = db::credential_conn(conn, &contribution.credential).await?;
            credentials.insert(contribution.credential.clone(), info);
        }
    }
    let contribution_ids: BTreeSet<_> = contributions
        .iter()
        .map(|(contribution, _)| contribution.id.clone())
        .collect();
    let root_admissions: Vec<ActiveRootAdmission> = db::active_root_admissions(conn)
        .await?
        .into_iter()
        .filter(|admission| {
            contribution_ids.contains(&admission.contribution) && admission.scope.covers(look, body)
        })
        .collect();
    let family = family_id(look)?;
    let mut dependencies = vec![
        DependencyRef::required(
            DependencyKind::Schema,
            DependencyTarget::published_schema(&PublishedSchemaSnapshot::new(
                body.clone(),
                snapshot_version,
            )),
        ),
        DependencyRef::required(
            DependencyKind::Transform,
            DependencyTarget::transform(body, transforms_version),
        ),
        DependencyRef::required(
            DependencyKind::RootWeighting,
            DependencyTarget::root_weighting_global(),
        ),
        DependencyRef::required(
            DependencyKind::RootWeighting,
            DependencyTarget::root_weighting_family(&family),
        ),
        DependencyRef::required(
            DependencyKind::RootWeighting,
            DependencyTarget::root_weighting_body(body),
        ),
    ];
    if let Some(profile) = profile {
        dependencies.push(DependencyRef::required(
            DependencyKind::Profile,
            DependencyTarget::profile(profile, transforms_version),
        ));
    }
    for (contribution, images) in &contributions {
        if let Ok(id) = ContributionRef::new(contribution.id.as_str()) {
            dependencies.push(DependencyRef::required(
                DependencyKind::Contribution,
                DependencyTarget::contribution(&id),
            ));
        }
        if let Ok(id) = StandingRef::new(contribution.credential.as_str()) {
            dependencies.push(DependencyRef::required(
                DependencyKind::Standing,
                DependencyTarget::standing(&id),
            ));
        }
        if let Ok(id) = IdentityResolutionRef::new(contribution.credential.as_str()) {
            dependencies.push(DependencyRef::required(
                DependencyKind::IdentityResolution,
                DependencyTarget::identity_resolution(&id),
            ));
        }
        for image in images {
            if let Ok(id) = ImageRef::new(image.id.as_str()) {
                dependencies.push(DependencyRef::required(
                    DependencyKind::Image,
                    DependencyTarget::image(&id),
                ));
            }
        }
    }
    for admission in &root_admissions {
        if let Ok(id) = RootAdmissionRef::new(admission.id.as_str()) {
            dependencies.push(DependencyRef::required(
                DependencyKind::RootAdmission,
                DependencyTarget::root_admission(&id),
            ));
        }
    }
    dependencies.sort();
    dependencies.dedup();
    let generations =
        model_store::observe_dependency_snapshot(conn, &dependencies, now_unix()).await?;
    Ok(ObservedPool {
        contributions,
        credentials,
        observation: EvidenceObservation {
            snapshot_version: CommunitySnapshotVersion::new(snapshot_version),
            dependencies: generations,
            root_admissions,
            identity_links,
            native_contributors: BTreeMap::new(),
            published_contributors: BTreeMap::new(),
        },
    })
}

async fn capture_pool(
    conn: &mut SqliteConnection,
    config: &WorkerConfig,
    body: &BodyId,
    look: &LookSlug,
    realization: &BodyRealizationId,
    experimental: bool,
) -> Result<CapturedPool> {
    Ok(
        capture_pool_if_current(conn, config, body, look, realization, experimental, None)
            .await?
            .expect("unconditional capture"),
    )
}

async fn capture_pool_if_current(
    conn: &mut SqliteConnection,
    config: &WorkerConfig,
    body: &BodyId,
    look: &LookSlug,
    realization: &BodyRealizationId,
    experimental: bool,
    expected: Option<&ConsistencySnapshot>,
) -> Result<Option<CapturedPool>> {
    if &realization.body != body {
        return Err(WorkerError::Data(format!(
            "realization body {} does not match {body}",
            realization.body
        )));
    }
    let identity = db::published_snapshot_identity(conn).await?;
    if expected.is_some_and(|snapshot| snapshot.published_identity != identity) {
        return Ok(None);
    }
    let (snapshot_version, snapshot_root) = match &identity {
        Some((version, hash)) => {
            let root = crate::body::verified_snapshot_root(config, *version, hash)?;
            (*version, root)
        }
        None => (0, config.data.clone()),
    };
    let data = DataDir::new(snapshot_root);
    let (resources, body_source, schema_source) = data.load_with_bytes(body)?;
    let (transforms, profile_bytes) =
        match TransformDir::new(&config.transforms).load_with_bytes(body) {
            Err(WorkerError::TransformUnavailable { .. }) if expected.is_some() => return Ok(None),
            result => result?,
        };
    let profile_hash = Sha256Hex::from_bytes(Sha256::digest(&profile_bytes).into());
    let profile = ProfileId::new(profile_hash.to_hex()).ok();
    let source_digest = if experimental {
        let mut hasher = SnapshotHasher(Sha256::new());
        hasher.record(&(
            "looklab-experimental-sources-v1",
            body,
            look,
            realization,
            &identity,
            transforms.version(),
            &profile_hash,
            &body_source,
            &schema_source,
        ))?;
        Some(hasher.finish())
    } else {
        None
    };
    if expected.is_some_and(|snapshot| Some(&snapshot.source_digest) != source_digest.as_ref()) {
        return Ok(None);
    }
    // Only validate the requested scope after checking that its authority has
    // not changed. A replaced schema may no longer define this realization.
    let epoch = resources
        .schema
        .epochs
        .iter()
        .find(|epoch| epoch.id == realization.epoch.get())
        .ok_or_else(|| {
            WorkerError::Data(format!(
                "epoch {} is not in the schema of {body}",
                realization.epoch.get()
            ))
        })?;
    if !epoch
        .native_sims
        .iter()
        .any(|sim| sim.key == realization.native_sim)
    {
        return Err(WorkerError::Data(format!(
            "sim `{}` is not in epoch {} of {body}",
            realization.native_sim.as_str(),
            realization.epoch.get()
        )));
    }
    let observed = observe(
        conn,
        body,
        look,
        realization,
        &resources,
        transforms.version(),
        profile.as_ref(),
        snapshot_version,
    )
    .await?;
    let consistency_snapshot = if let Some(source_digest) = source_digest {
        let mut hasher = SnapshotHasher(Sha256::new());
        hasher.record(&("looklab-experimental-pool-v1", &source_digest))?;
        hash_inventory(&mut hasher, &observed)?;
        // Honest duplicate reconciliation resolves serial identity across all
        // bodies; a new external bridge can alter the local duplicate groups.
        let mut global_links = db::serial_links_conn(conn).await?;
        global_links.sort_unstable();
        for (credential, hmac) in global_links {
            hasher.record(&("global_serial_link", credential.as_str(), hmac))?;
        }
        Some(ConsistencySnapshot {
            digest: hasher.finish(),
            body: body.clone(),
            look: look.clone(),
            realization: realization.clone(),
            published_identity: identity,
            source_digest,
        })
    } else {
        None
    };
    Ok(Some(CapturedPool {
        data,
        resources,
        transforms,
        observed,
        consistency_snapshot,
    }))
}

/// Capture the exact input without decoding any sample blobs.
pub(crate) async fn consistency_snapshot(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    body: &BodyId,
    look: &LookSlug,
    realization: &BodyRealizationId,
) -> Result<ConsistencySnapshot> {
    let mut tx = model_store::begin_immediate(db_pool).await?;
    let captured = capture_pool(&mut tx, config, body, look, realization, true).await?;
    tx.commit().await?;
    Ok(captured.consistency_snapshot.expect("experimental capture"))
}

/// Re-read input under the caller's write transaction, including newly admitted
/// rows and any expired identity links. No sample blobs are decoded.
pub(crate) async fn consistency_snapshot_matches(
    conn: &mut SqliteConnection,
    config: &WorkerConfig,
    snapshot: &ConsistencySnapshot,
) -> Result<bool> {
    let captured = match capture_pool_if_current(
        conn,
        config,
        &snapshot.body,
        &snapshot.look,
        &snapshot.realization,
        true,
        Some(snapshot),
    )
    .await
    {
        Err(WorkerError::ModelStore(model_store::StoreError::RevokedDependency { .. })) => {
            return Ok(false);
        }
        result => result?,
    };
    Ok(captured.and_then(|pool| pool.consistency_snapshot).as_ref() == Some(snapshot))
}

/// Build one realization's pool for one native family.
pub async fn build(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    body: &BodyId,
    look: &LookSlug,
    realization: &BodyRealizationId,
    scope: &EvidenceScope,
) -> Result<LookPool> {
    let mut tx = model_store::begin_immediate(db_pool).await?;
    let CapturedPool {
        data,
        resources,
        transforms,
        consistency_snapshot,
        observed:
            ObservedPool {
                contributions,
                credentials,
                observation,
            },
    } = capture_pool(
        &mut tx,
        config,
        body,
        look,
        realization,
        *scope == EvidenceScope::Experimental,
    )
    .await?;
    tx.commit().await?;
    let family = family_id(look)?;

    let mut images = Vec::new();
    let mut charts = Vec::new();
    for (contribution, rows) in contributions {
        let credential = credentials
            .get(&contribution.credential)
            .cloned()
            .ok_or_else(|| WorkerError::Data("missing credential row".to_owned()))?;
        let contributor = EffectiveContributorId::from(credential.trust);
        let epoch_schema = epoch_for(&resources.schema, &contribution.firmware)?;
        let (settings, unknown) = model_settings(&contribution.settings, epoch_schema)?;
        let epoch = epoch_schema.id;
        let role = match contribution.intent {
            db::ContributionIntent::Native => EvidenceRole::Native,
            db::ContributionIntent::Recipe => EvidenceRole::Recipe,
            db::ContributionIntent::Card => continue,
        };
        let setting_source: BTreeMap<ControlKey, SettingSource> = contribution
            .settings
            .entries()
            .iter()
            .map(|entry| (entry.key.clone(), entry.source))
            .collect();
        let exposure_mode = exposure_mode(&resources.schema, epoch, &settings)?;
        for row in rows {
            let metadata: ManifestMetadata = serde_json::from_str(&row.meta_json)?;
            if looklab_server::intake::Disposition::of(&metadata).excluded() {
                continue;
            }
            let path = db::blob_path(&config.blobs, &row.samples_hash);
            let bytes = std::fs::read(&path)
                .map_err(|error| WorkerError::Data(format!("{}: {error}", path.display())))?;
            if bytes.starts_with(&looklab_samples::PATCH_MAGIC) {
                if role != EvidenceRole::Native
                    || contribution.kind != looklab_upload::ContributionKind::Chart
                {
                    continue;
                }
                let standing =
                    Standing::resolve(credential.tier, credential.scope.as_ref(), look, body);
                let admission = observation
                    .root_admissions
                    .iter()
                    .find(|admission| admission.contribution == contribution.id);
                let approved = admission.is_some() || row.status == Some(ImageOutcome::Accepted);
                let session = if standing == Standing::New || !approved {
                    Err(ChartWait::Eligibility)
                } else {
                    chart_session(
                        &bytes,
                        &row.meta_json,
                        &transforms,
                        standing.factor(&TrustParams::default()) * credential.reputation.value(),
                    )?
                };
                let reason = session.as_ref().err().copied().map(ChartWait::code);
                sqlx::query("UPDATE contribution_images SET status_reason = ?
                    WHERE id = ? AND status_reason IS NOT ? AND status != 'quarantined'
                    AND (status_reason IS NULL OR status_reason IN (
                        'chart_waiting_for_calibration_eligibility', 'chart_waiting_for_as_shot_illuminant',
                        'chart_waiting_for_colorchecker24_reference'))")
                    .bind(reason).bind(row.id.as_str()).bind(reason).execute(db_pool).await?;
                if let Ok(session) = session {
                    let stored_group: Option<String> = sqlx::query_scalar(
                        "SELECT rerender_group FROM contribution_images WHERE id = ?",
                    )
                    .bind(row.id.as_str())
                    .fetch_one(db_pool)
                    .await?;
                    let id = row.id.as_str();
                    let group = model_store::EvidenceGroupId::new(
                        stored_group
                            .map_or_else(|| id.clone(), |group| format!("rerender-{group}")),
                    )?;
                    let id_error = |error: looklab_schema::QualificationValueError| {
                        WorkerError::Data(error.to_string())
                    };
                    charts.push(ChartAnchor {
                        session,
                        image: ImageRef::new(&id).map_err(id_error)?,
                        samples_hash: Sha256Hex::from_bytes(row.samples_hash),
                        group,
                        contribution: ContributionRef::new(contribution.id.as_str())
                            .map_err(id_error)?,
                        standing: StandingRef::new(credential.id.as_str()).map_err(id_error)?,
                        admission: admission
                            .map(|admission| RootAdmissionRef::new(admission.id.as_str()))
                            .transpose()
                            .map_err(id_error)?,
                        credential: credential.trust,
                        capture_month: metadata.capture_month,
                    });
                }
                continue;
            }
            let samples = looklab_samples::decode(&bytes)?;
            let transform = transforms.matrix_for(None, samples.header().wb_multipliers)?;
            let (axes, admitted) = axes_and_admission(&samples, &transform, scope);
            let coverage = coverage_of(&axes)?;
            let clip_fraction = clip_fraction(&samples, &admitted);
            let capture = meta::capture_tuple(&row.meta_json)?;
            let outcome = row.status;
            let physical = physical_context_from_meta(&contribution, epoch, &row.meta_json);
            let eligibility = eligibility(
                epoch_schema,
                &family,
                body,
                physical.as_ref(),
                &settings,
                &unknown,
                scope,
            );
            let image_eligibility = if !eligibility.is_eligible() {
                eligibility
            } else if admitted.iter().any(|admitted| *admitted) {
                EvidenceEligibility::Eligible
            } else {
                EvidenceEligibility::Ineligible(vec![EvidenceBlocker::NoAdmittedSamples])
            };
            images.push(PoolImage {
                image: row,
                contribution: contribution.clone(),
                credential: credential.clone(),
                contributor,
                samples: Arc::new(samples),
                transform,
                realization: realization.clone(),
                physical,
                epoch,
                settings: settings.clone(),
                setting_source: setting_source.clone(),
                exposure_mode,
                outcome,
                capture,
                coverage,
                axes: Arc::new(axes),
                admitted: Arc::new(admitted),
                clip_fraction,
                role,
                eligibility: image_eligibility,
            });
        }
    }
    images.sort_by_key(|left| left.image.id.as_str());

    Ok(LookPool {
        body: body.clone(),
        look: look.clone(),
        realization: realization.clone(),
        resources,
        transforms,
        images,
        charts: charts.into(),
        snapshot_version: observation.snapshot_version,
        data,
        observation,
        consistency_snapshot,
    })
}

/// Resolves stage contributor graphs once over the union of admitted links.
pub fn resolve_contributors<'a>(pools: impl IntoIterator<Item = &'a mut LookPool>) -> Result<()> {
    let pools: Vec<_> = pools.into_iter().collect();
    let (native_trust, native_links) = admitted_links(pools.iter().map(|pool| &**pool), false);
    let (published_trust, published_links) = admitted_links(pools.iter().map(|pool| &**pool), true);
    let native_map = resolve_effective_contributors(native_trust, &native_links);
    let published_map = resolve_effective_contributors(published_trust, &published_links);
    for pool in pools {
        pool.observation.native_contributors = native_map.clone();
        pool.observation.published_contributors = published_map.clone();
        for image in &mut pool.images {
            image.contributor = pool
                .observation
                .contributor(EvidenceStage::Native, image.credential.trust);
        }
    }
    Ok(())
}

pub(crate) fn subject_contributors(
    pool: &LookPool,
    stage: EvidenceStage,
) -> BTreeMap<TrustCredentialId, EffectiveContributorId> {
    let (credentials, links) =
        admitted_links(std::iter::once(pool), stage == EvidenceStage::Published);
    resolve_effective_contributors(credentials, &links)
}

fn admitted_links<'a>(
    pools: impl IntoIterator<Item = &'a LookPool>,
    include_recipe: bool,
) -> (BTreeSet<TrustCredentialId>, Vec<SerialLink>) {
    let mut credentials = BTreeSet::new();
    let mut links = BTreeSet::new();
    for pool in pools {
        for (credential, hmac) in &pool.observation.identity_links {
            links.insert((*credential, *hmac.as_bytes()));
        }
        for image in &pool.images {
            if !image.is_eligible()
                || !image.admitted.iter().any(|admitted| *admitted)
                || (!include_recipe && image.role != EvidenceRole::Native)
            {
                continue;
            }
            credentials.insert(image.credential.trust);
            if let Some(hmac) = image.contribution.serial_hmac {
                links.insert((image.credential.trust, hmac));
            }
        }
    }
    (
        credentials,
        links
            .into_iter()
            .map(|(credential, hmac)| SerialLink {
                credential,
                hmac: looklab_meta::SerialHmac::from_bytes(hmac),
            })
            .collect(),
    )
}

/// Every eligible realization pool for one body and native family.
pub async fn build_all(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    body: &BodyId,
    look: &LookSlug,
    scope: &EvidenceScope,
) -> Result<Vec<LookPool>> {
    let resources = crate::body::published_data_dir(db_pool, config)
        .await?
        .load(body)?;
    let rows = db::body_pool(db_pool, body).await?;
    let mut realizations = BTreeSet::new();
    for (contribution, images) in rows {
        if contribution.body != *body || !is_colour_contribution(&contribution) || images.is_empty()
        {
            continue;
        }
        let Some((realization, family)) = realization_scope(&resources, &contribution)? else {
            continue;
        };
        if &family == look {
            realizations.insert(realization);
        }
    }
    let mut pools = Vec::with_capacity(realizations.len());
    for realization in realizations {
        pools.push(build(db_pool, config, body, look, &realization, scope).await?);
    }
    resolve_contributors(&mut pools)?;
    Ok(pools)
}

pub async fn family_realizations(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    look: &LookSlug,
) -> Result<Vec<(BodyId, BodyRealizationId)>> {
    let data = crate::body::published_data_dir(db_pool, config).await?;
    let contributions = db::all_contributions(db_pool).await?;
    let mut by_body: BTreeMap<BodyId, Vec<ContributionRow>> = BTreeMap::new();
    for contribution in contributions {
        if !is_colour_contribution(&contribution) {
            continue;
        }
        by_body
            .entry(contribution.body.clone())
            .or_default()
            .push(contribution);
    }
    let mut scopes = BTreeSet::new();
    for (body, contributions) in by_body {
        let resources = match data.load(&body) {
            Ok(resources) => resources,
            Err(error) => {
                tracing::warn!(%body, %error, "skipping body without loadable resources");
                continue;
            }
        };
        for contribution in contributions {
            let Some((realization, family)) = realization_scope(&resources, &contribution)? else {
                continue;
            };
            if &family != look {
                continue;
            }
            scopes.insert((body.clone(), realization));
        }
    }
    Ok(scopes.into_iter().collect())
}

pub async fn family_pools(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    look: &LookSlug,
    scope: &EvidenceScope,
) -> Result<Vec<LookPool>> {
    let mut pools = Vec::new();
    for (body, realization) in family_realizations(db_pool, config, look).await? {
        pools.push(build(db_pool, config, &body, look, &realization, scope).await?);
    }
    resolve_contributors(&mut pools)?;
    Ok(pools)
}

pub(crate) fn model_settings(
    wire: &ControlSettings,
    epoch: &looklab_schema::Epoch,
) -> Result<(Settings, Vec<ControlKey>)> {
    let mut settings = Settings::new();
    let mut unknown = Vec::new();
    for entry in wire.entries() {
        let Some(control) = epoch
            .controls
            .iter()
            .find(|control| control.key == entry.key)
        else {
            unknown.push(entry.key.clone());
            continue;
        };
        let step = entry.step.get();
        let value = match control.kind {
            ControlType::Int | ControlType::Decimal => ControlValue::Step(step),
            ControlType::Enum => {
                let value = usize::try_from(step)
                    .ok()
                    .and_then(|index| control.values.as_ref()?.get(index))
                    .ok_or_else(|| {
                        WorkerError::Data(format!(
                            "control {} has no value at step {step}",
                            entry.key
                        ))
                    })?;
                ControlValue::Enum(value.clone())
            }
            ControlType::Bool => match step {
                0 => ControlValue::Bool(false),
                1 => ControlValue::Bool(true),
                _ => {
                    return Err(WorkerError::Data(format!(
                        "control {} has no boolean value at step {step}",
                        entry.key
                    )));
                }
            },
        };
        settings.set(entry.key.clone(), value);
    }
    Ok((settings, unknown))
}

fn default_value(control: &Control) -> Option<ControlValue> {
    match &control.default {
        ControlDefault::Number(number) => {
            let step = control.step.as_ref()?;
            number.div_exact(step).map(ControlValue::Step)
        }
        ControlDefault::Enum(value) => Some(ControlValue::Enum(value.clone())),
        ControlDefault::Bool(value) => Some(ControlValue::Bool(*value)),
    }
}

fn setting_value(value: &SettingValue) -> ControlValue {
    match value {
        SettingValue::Step(step) => ControlValue::Step(*step),
        SettingValue::Enum(value) => ControlValue::Enum(value.clone()),
        SettingValue::Bool(value) => ControlValue::Bool(*value),
    }
}

fn combination_matches(
    epoch: &looklab_schema::Epoch,
    family: &LookId,
    settings: &Settings,
    combination: &SettingCombination,
) -> bool {
    if combination.is_empty() {
        return false;
    }
    for control in epoch
        .controls
        .iter()
        .filter(|control| control.scope.includes(family) && control.look_affecting)
    {
        let Some(value) = combination.get(&control.key) else {
            return false;
        };
        if settings.get(&control.key) != Some(&setting_value(value)) {
            return false;
        }
    }
    combination
        .iter()
        .all(|(key, value)| settings.get(key) == Some(&setting_value(value)))
}

pub(crate) fn defaults_match(
    epoch: &looklab_schema::Epoch,
    family: &LookId,
    settings: &Settings,
) -> bool {
    epoch
        .controls
        .iter()
        .filter(|control| control.scope.includes(family) && control.look_affecting)
        .all(|control| {
            let Some(default) = default_value(control) else {
                return false;
            };
            settings.get(&control.key) == Some(&default)
        })
}

/// Whether the image's settings state a look-affecting control away from its default.
/// Missing values are unknown and state nothing.
pub(crate) fn is_control_evidence(pool: &LookPool, image: &PoolImage) -> Result<bool> {
    let family = family_id(&pool.look)?;
    let Some(epoch) = pool
        .resources
        .schema
        .epochs
        .iter()
        .find(|epoch| epoch.id == image.epoch)
    else {
        return Ok(false);
    };
    Ok(states_non_default(epoch, &family, &image.settings))
}

fn states_non_default(epoch: &looklab_schema::Epoch, family: &LookId, settings: &Settings) -> bool {
    epoch
        .controls
        .iter()
        .filter(|control| control.scope.includes(family) && control.look_affecting)
        .any(|control| {
            matches!(
                (settings.get(&control.key), default_value(control)),
                (Some(value), Some(default)) if *value != default
            )
        })
}

pub(crate) fn point_matches(
    point: &looklab_schema::AssessedPoint,
    defaults_assessed: bool,
    epoch: &looklab_schema::Epoch,
    family: &LookId,
    pinned: &crate::assessment::PinnedModes,
    physical: Option<&PhysicalContext>,
    settings: &Settings,
) -> bool {
    let Some((point_firmware, point_wb_mode)) = crate::assessment::resolve_point(point, pinned)
    else {
        return false;
    };
    let Some(physical) = physical else {
        return false;
    };
    if physical.firmware != point_firmware || physical.wb_mode != point_wb_mode {
        return false;
    }
    if point.settings.is_empty() {
        return defaults_assessed && defaults_match(epoch, family, settings);
    }
    combination_matches(epoch, family, settings, &point.settings)
}

fn scalar_of(control: &Control, value: &ControlValue) -> Option<ScalarValue> {
    match (control.kind, value) {
        (ControlType::Int | ControlType::Decimal, ControlValue::Step(index)) => {
            control.value_at(*index).map(ScalarValue::Number)
        }
        (ControlType::Enum, ControlValue::Enum(name)) => {
            Some(ScalarValue::Text(name.as_str().to_owned()))
        }
        (ControlType::Bool, ControlValue::Bool(value)) => Some(ScalarValue::Bool(*value)),
        _ => None,
    }
}

pub(crate) fn eligibility(
    epoch: &looklab_schema::Epoch,
    family: &LookId,
    body: &BodyId,
    physical: Option<&PhysicalContext>,
    settings: &Settings,
    unknown: &[ControlKey],
    scope: &EvidenceScope,
) -> EvidenceEligibility {
    let mut blockers = BTreeSet::new();
    for key in unknown {
        blockers.insert(EvidenceBlocker::UnknownControl {
            control: key.clone(),
        });
    }
    for control in &epoch.controls {
        if !control.scope.includes(family) {
            continue;
        }
        if control.spatial
            && let Some(Tolerated::Values(allowed)) = control.tolerated.as_ref()
        {
            let value = settings
                .get(&control.key)
                .and_then(|value| scalar_of(control, value))
                .or_else(|| {
                    default_value(control)
                        .as_ref()
                        .and_then(|value| scalar_of(control, value))
                });
            match value {
                Some(value) if allowed.contains(&value) => {}
                Some(_) => {
                    blockers.insert(EvidenceBlocker::SpatialNotTolerated {
                        control: control.key.clone(),
                    });
                }
                None => {
                    blockers.insert(EvidenceBlocker::MissingSetting {
                        control: control.key.clone(),
                    });
                }
            }
        }
    }
    if !blockers.is_empty() {
        return EvidenceEligibility::Ineligible(blockers.into_iter().collect());
    }
    if scope.includes(epoch, family, body, physical, settings) {
        EvidenceEligibility::Eligible
    } else {
        EvidenceEligibility::Ineligible(vec![EvidenceBlocker::OutOfScope])
    }
}

/// The exposure mode a settings map selects: the first enum control whose value
/// names an exposure mode key; mode 0 when none does, and no schema default counts.
fn exposure_mode(
    schema: &ControlSchema,
    epoch: u32,
    settings: &Settings,
) -> Result<ExposureModeId> {
    let epoch = schema
        .epochs
        .iter()
        .find(|candidate| candidate.id == epoch)
        .ok_or_else(|| WorkerError::Data(format!("body schema has no epoch {epoch}")))?;
    for control in &epoch.controls {
        if control.kind != ControlType::Enum || !control.affects.contains(&Affects::Exposure) {
            continue;
        }
        let Some(ControlValue::Enum(selected)) = settings.get(&control.key) else {
            continue;
        };
        if let Some(index) = epoch
            .exposure_modes
            .iter()
            .position(|mode| mode.key.as_str() == selected.as_str())
        {
            return u32::try_from(index)
                .map(ExposureModeId)
                .map_err(|_| WorkerError::Data("too many exposure modes".to_owned()));
        }
    }
    Ok(ExposureModeId(0))
}

/// The schema key of the exposure mode `settings` selects.
pub(crate) fn exposure_mode_key(
    schema: &ControlSchema,
    epoch: u32,
    settings: &Settings,
) -> Result<looklab_schema::ExposureModeKey> {
    let declared = schema
        .epochs
        .iter()
        .find(|candidate| candidate.id == epoch)
        .ok_or_else(|| WorkerError::Data(format!("body schema has no epoch {epoch}")))?;
    let mode = exposure_mode(schema, epoch, settings)?;
    declared
        .exposure_modes
        .get(mode.0 as usize)
        .map(|mode| mode.key.clone())
        .ok_or_else(|| WorkerError::Data(format!("exposure mode {} is not declared", mode.0)))
}

fn axes_and_admission(
    samples: &SampleSet,
    transform: &Mat3,
    scope: &EvidenceScope,
) -> (Vec<(f64, f64, f64)>, Vec<bool>) {
    let mut axes = Vec::new();
    let mut admitted = Vec::with_capacity(samples.n());
    for rgb in samples.in_rgb() {
        let xyz = transform.mul_vec(rgb.map(f64::from));
        if !(xyz[0].is_finite() && xyz[1].is_finite() && xyz[2].is_finite()) {
            admitted.push(false);
            continue;
        }
        let input = LookInput::new(looklab_color::Xyz::from_array(xyz));
        let accepted = scope.admits_sample(&input, samples.header().output_space);
        admitted.push(accepted);
        if accepted {
            axes.push((
                input.s.clamp(EXPOSURE_MIN, EXPOSURE_MAX),
                input.h_in,
                input.c_in,
            ));
        }
    }
    (axes, admitted)
}

fn coverage_of(axes: &[(f64, f64, f64)]) -> Result<Option<RegionCoverage>> {
    if axes.is_empty() {
        return Ok(None);
    }
    let mut counts: BTreeMap<Region, f64> = BTreeMap::new();
    for (s, hue, _chroma) in axes {
        let region = Region::from_probe(*s, *hue)?;
        *counts.entry(region).or_insert(0.0) += 1.0;
    }
    Ok(Some(RegionCoverage::from_shares(counts)?))
}

fn clip_fraction(samples: &SampleSet, admitted: &[bool]) -> f64 {
    let count = admitted.iter().filter(|admitted| **admitted).count();
    if count == 0 {
        return 0.0;
    }
    let clipped = samples
        .flags()
        .iter()
        .zip(admitted)
        .filter(|(flags, admitted)| **admitted && flags.contains(SampleFlags::NEAR_CLIP_OUTPUT))
        .count();
    clipped as f64 / count as f64
}

pub async fn looks_for_body(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    body: &BodyId,
) -> Result<Vec<LookSlug>> {
    let resources = crate::body::published_data_dir(db_pool, config)
        .await?
        .load(body)?;
    let rows = db::body_pool(db_pool, body).await?;
    let mut looks = Vec::new();
    for (contribution, images) in rows {
        if images.is_empty() || contribution.body != *body || !is_colour_contribution(&contribution)
        {
            continue;
        }
        if let Some((_, look)) = realization_scope(&resources, &contribution)? {
            looks.push(look);
        }
    }
    looks.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    looks.dedup();
    Ok(looks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numerical_identity_uses_native_mapping_for_every_role() {
        let credential_x = TrustCredentialId::from_u128(7);
        let credential_y = TrustCredentialId::from_u128(9);
        let published = EffectiveContributorId::from(TrustCredentialId::from_u128(1));
        let native = EffectiveContributorId::from(TrustCredentialId::from_u128(2));
        let observation = EvidenceObservation {
            snapshot_version: CommunitySnapshotVersion::SHIPPED,
            dependencies: Vec::new(),
            root_admissions: Vec::new(),
            identity_links: Vec::new(),
            native_contributors: BTreeMap::from([(credential_x, native), (credential_y, native)]),
            published_contributors: BTreeMap::from([
                (credential_x, published),
                (credential_y, native),
            ]),
        };
        assert_eq!(
            observation.contributor(EvidenceStage::Native, credential_x),
            native
        );
        assert_eq!(
            observation.contributor(EvidenceStage::Native, credential_y),
            native
        );
        assert_eq!(
            observation.contributor(EvidenceStage::Published, credential_x),
            published
        );
    }

    #[tokio::test]
    async fn experimental_snapshot_fences_inventory_and_source_pins_without_samples() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("looklab.sqlite3");
        let db_pool = looklab_server::open_database(&db_path).await.unwrap();
        // No sample directory or blob files: this must stay a metadata-only read.
        let mut config = WorkerConfig::new(db_path, dir.path().join("blobs"));
        config.data = dir.path().join("data");
        config.transforms = dir.path().join("transforms");
        std::fs::create_dir_all(config.data.join("bodies")).unwrap();
        std::fs::create_dir_all(&config.transforms).unwrap();
        let shipped = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/bodies");
        for file in ["fujifilm-x-t5.body.yaml", "fujifilm-x-t5.yaml"] {
            std::fs::copy(shipped.join(file), config.data.join("bodies").join(file)).unwrap();
        }
        let transform_path = config.transforms.join("fujifilm-x-t5.yaml");
        let transform = "format: looklab-transform/1\nversion: 1\ncamera_to_xyz:\n  - [1.0, 0.0, 0.0]\n  - [0.0, 1.0, 0.0]\n  - [0.0, 0.0, 1.0]\n";
        std::fs::write(&transform_path, transform).unwrap();
        let body = BodyId::new("fujifilm/x-t5").unwrap();
        let look = LookSlug::new("classic-chrome").unwrap();
        let realization = BodyRealizationId {
            body: body.clone(),
            epoch: ControlEpochId::new(1),
            native_sim: SimKey::new("classic_chrome").unwrap(),
        };
        let read = || consistency_snapshot(&db_pool, &config, &body, &look, &realization);
        let empty = read().await.unwrap();
        let credential = looklab_server::CredentialId::new();
        sqlx::query(
            "INSERT INTO credentials
            (id, credential_id, webauthn_credential, tier, roles, reputation, created_at, status)
            VALUES (?, ?, '{}', 'new', '[]', 1.0, 0, 'active')",
        )
        .bind(credential.as_str())
        .bind(b"test-key".as_slice())
        .execute(&db_pool)
        .await
        .unwrap();
        let contribution = looklab_server::ContributionId::new();
        let serial = [0x97u8; 32];
        sqlx::query(
            "INSERT INTO contributions
            (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, serial_hmac,
             intent, body_id, firmware_version, sim_key, settings, status, created_at)
            VALUES (?, ?, x'00', x'00', 'pow', 'library', ?, 'native', ?, '1.50',
                    'classic_chrome', '[]', 'pending', 100)",
        )
        .bind(contribution.as_str())
        .bind(credential.as_str())
        .bind(serial.as_slice())
        .bind(body.as_str())
        .execute(&db_pool)
        .await
        .unwrap();
        let sample_hash = [0x13u8; 32];
        sqlx::query("INSERT INTO blobs (hash, ref_count) VALUES (?, 3)")
            .bind(sample_hash.as_slice())
            .execute(&db_pool)
            .await
            .unwrap();
        async fn append(
            db: &SqlitePool,
            contribution: &looklab_server::ContributionId,
            samples: &[u8],
        ) {
            sqlx::query(
                "INSERT INTO contribution_images
                (id, contribution_id, samples_hash, n_samples, meta, status)
                VALUES (?, ?, ?, 9, '{}', 'pending')",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(contribution.as_str())
            .bind(samples)
            .execute(db)
            .await
            .unwrap();
        }
        append(&db_pool, &contribution, &sample_hash).await;
        let first = read().await.unwrap();
        assert_ne!(empty.digest, first.digest);
        append(&db_pool, &contribution, &sample_hash).await;
        let another = looklab_server::ContributionId::new();
        sqlx::query("INSERT INTO contributions
            (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, serial_hmac,
             intent, body_id, firmware_version, sim_key, settings, status, created_at)
            SELECT ?, credential_id, batch_manifest_hash, session_token_hash, pow, kind, serial_hmac,
             intent, body_id, firmware_version, sim_key, settings, status, created_at
            FROM contributions WHERE id = ?")
            .bind(another.as_str()).bind(contribution.as_str())
            .execute(&db_pool).await.unwrap();
        append(&db_pool, &another, &sample_hash).await;
        let second = read().await.unwrap();
        assert_ne!(first.digest, second.digest);
        let mut tx = model_store::begin_immediate(&db_pool).await.unwrap();
        assert!(
            !consistency_snapshot_matches(&mut tx, &config, &first)
                .await
                .unwrap()
        );
        assert!(
            consistency_snapshot_matches(&mut tx, &config, &second)
                .await
                .unwrap()
        );
        let mut observed = capture_pool(&mut tx, &config, &body, &look, &realization, true)
            .await
            .unwrap()
            .observed;
        let mut hasher = SnapshotHasher(Sha256::new());
        hash_inventory(&mut hasher, &observed).unwrap();
        let digest = hasher.finish();
        observed.contributions.reverse();
        for (_, images) in &mut observed.contributions {
            images.reverse();
        }
        let mut hasher = SnapshotHasher(Sha256::new());
        hash_inventory(&mut hasher, &observed).unwrap();
        assert_eq!(digest, hasher.finish());
        tx.commit().await.unwrap();
        assert!(!format!("{second:?}").contains(&db::hex(&serial)));
        assert!(!format!("{second:?}").contains("test-key"));

        std::fs::write(
            &transform_path,
            format!("{transform}\n# exact source changed\n"),
        )
        .unwrap();
        assert_ne!(second.digest, read().await.unwrap().digest);
        let mut tx = model_store::begin_immediate(&db_pool).await.unwrap();
        assert!(
            !consistency_snapshot_matches(&mut tx, &config, &second)
                .await
                .unwrap()
        );
        tx.commit().await.unwrap();
        std::fs::write(&transform_path, transform).unwrap();
        assert_eq!(second, read().await.unwrap());
        let schema_path = config.data.join("bodies/fujifilm-x-t5.yaml");
        let schema = std::fs::read_to_string(&schema_path).unwrap();
        std::fs::write(
            &schema_path,
            format!("{schema}\n# exact schema source changed\n"),
        )
        .unwrap();
        assert_ne!(second.digest, read().await.unwrap().digest);
        let mut tx = model_store::begin_immediate(&db_pool).await.unwrap();
        assert!(
            !consistency_snapshot_matches(&mut tx, &config, &second)
                .await
                .unwrap()
        );
        tx.commit().await.unwrap();
        std::fs::write(&schema_path, schema).unwrap();
        let external = looklab_server::ContributionId::new();
        sqlx::query(
            "INSERT INTO contributions
            (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, serial_hmac,
             intent, body_id, firmware_version, sim_key, settings, status, created_at)
            SELECT ?, credential_id, batch_manifest_hash, session_token_hash, pow, kind, ?,
             intent, 'fujifilm/x-t4', firmware_version, sim_key, settings, status, created_at
            FROM contributions WHERE id = ?",
        )
        .bind(external.as_str())
        .bind([0x81u8; 32].as_slice())
        .bind(contribution.as_str())
        .execute(&db_pool)
        .await
        .unwrap();
        let changed_links = read().await.unwrap();
        assert_ne!(second.digest, changed_links.digest);
        let mut tx = model_store::begin_immediate(&db_pool).await.unwrap();
        assert!(
            !consistency_snapshot_matches(&mut tx, &config, &second)
                .await
                .unwrap()
        );
        tx.commit().await.unwrap();

        sqlx::query(
            "UPDATE model_dependency_generations SET generation = generation + 1
            WHERE kind = ?",
        )
        .bind(DependencyKind::Image.as_str())
        .execute(&db_pool)
        .await
        .unwrap();
        let changed_generation = read().await.unwrap();
        assert_ne!(changed_links.digest, changed_generation.digest);
        sqlx::query("UPDATE credentials SET reputation = 1.3 WHERE id = ?")
            .bind(credential.as_str())
            .execute(&db_pool)
            .await
            .unwrap();
        assert_ne!(changed_generation.digest, read().await.unwrap().digest);
        sqlx::query("UPDATE contributions SET status = 'withdrawn' WHERE credential_id = ?")
            .bind(credential.as_str())
            .execute(&db_pool)
            .await
            .unwrap();
        let mut tx = model_store::begin_immediate(&db_pool).await.unwrap();
        assert!(
            !consistency_snapshot_matches(&mut tx, &config, &second)
                .await
                .unwrap()
        );
        // The global duplicate graph retains stored links even on withdrawals.
        assert!(
            !consistency_snapshot_matches(&mut tx, &config, &empty)
                .await
                .unwrap()
        );
        sqlx::query("UPDATE contributions SET serial_hmac = NULL")
            .execute(&mut *tx)
            .await
            .unwrap();
        assert!(
            consistency_snapshot_matches(&mut tx, &config, &empty)
                .await
                .unwrap()
        );
        tx.commit().await.unwrap();
    }
}
