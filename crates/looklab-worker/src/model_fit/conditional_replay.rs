// SPDX-License-Identifier: AGPL-3.0-or-later
use looklab_fit::hierarchical::{RealizationResume, realization_objective_nats};
use looklab_fit::{FitStage, PinnedNativeExposure};
use looklab_server::model_store::StoredRealizationRevision;

use super::*;

#[derive(Serialize)]
pub struct ConditionalReplayReport {
    pub target: FamilyTargetId,
    pub member: BodyRealizationId,
    pub joint_revision: RealizationRevisionId,
    pub pooled_cap_bound: Option<bool>,
    #[serde(flatten)]
    comparison: Option<ConditionalReplayComparison>,
}

#[derive(Serialize)]
struct ConditionalReplayComparison {
    pub native_certified: bool,
    pub conditional_at_joint_nats: f64,
    pub conditional_at_optimum_nats: f64,
    pub objective_drop_nats: f64,
    pub abs_clip_k: f64,
    pub max_abs_image_exposure_ev: f64,
    pub max_abs_image_wb_log_r: f64,
    pub max_abs_image_wb_log_b: f64,
    pub max_abs_response_coefficient: f64,
}

#[derive(Deserialize)]
struct JointProvenance {
    crm: Option<ControlResponseModel>,
    membership: EvidenceMembership,
    state: JointFitRows,
}

#[derive(Deserialize)]
struct JointFitRows {
    fit_rows: Vec<ImageId>,
    #[serde(default)]
    firmware_reference: Option<FirmwareId>,
    #[serde(default)]
    response_coefficients: Vec<f64>,
    pooled_cap: Option<bool>,
}

/// Replay the native-stage realizations of current family heads without writing the run directory.
pub async fn replay_conditional_members(
    config: &WorkerConfig,
    family: Option<&LookId>,
    mut report: impl FnMut(ConditionalReplayReport),
) -> Result<()> {
    let db_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&config.db)
                .read_only(true),
        )
        .await?;
    let plans = discover_plans(&db_pool, config, &[]).await?;
    let mut ran = false;
    for plan in plans {
        let Some(head) = &plan.head else { continue };
        if family.is_some_and(|family| family != &plan.family_id) {
            continue;
        }
        let target = &head.target;
        let snapshot = load_target_snapshot(&db_pool, config, &plan.family, target.version).await?;
        let Some((_, pins)) = load_pinned_fit_inputs(&db_pool, config, target).await? else {
            return Err(WorkerError::Data(format!(
                "{} has no numerical pins from a cold family refit",
                target.to_key()
            )));
        };
        for member in &plan.members {
            let subject = ModelSubject::BodyRealization {
                realization: member.realization.clone(),
            }
            .key();
            let mut conn = db_pool.acquire().await?;
            let revisions = model_store::realization_revisions(&mut conn, Some(&subject)).await?;
            let mut native = None;
            for revision in revisions.iter().filter(|revision| {
                revision.target == *target
                    && revision.estimator == RealizationEstimator::ComponentJoint
                    && revision.status == RealizationStatus::Candidate
            }) {
                let artifacts =
                    model_store::artifacts(&mut conn, "realization_revision", revision.id.as_str())
                        .await?;
                if artifacts
                    .iter()
                    .any(|artifact| artifact.role == ArtifactRole::NativeWarmState)
                {
                    native = Some((revision, artifacts));
                    break;
                }
            }
            let Some((revision, artifacts)) = native else {
                return Err(WorkerError::Data(format!(
                    "{subject} has no native component revision at {}",
                    target.to_key()
                )));
            };
            let body =
                model_store::body_state(&mut conn, &member.body, revision.body_state_version)
                    .await?
                    .ok_or_else(|| {
                        WorkerError::Data(format!("{subject} has no pinned component body state"))
                    })?;
            drop(conn);
            report(
                replay_member(
                    &db_pool,
                    config,
                    &plan.family,
                    member,
                    &snapshot.look,
                    &pins,
                    revision,
                    &body,
                    &artifacts,
                )
                .await?,
            );
            ran = true;
        }
    }
    if !ran {
        return Err(WorkerError::Data(
            "no current cohort member matched the replay selection".to_owned(),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn replay_member(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    family: &LookSlug,
    member: &ScopeMember,
    look: &Look,
    pins: &PinnedFitInputs,
    joint: &StoredRealizationRevision,
    body: &BodyStateRecord,
    artifacts: &[ArtifactBinding],
) -> Result<ConditionalReplayReport> {
    let load = |role| {
        let artifact = artifacts
            .iter()
            .find(|artifact| artifact.role == role)
            .ok_or_else(|| {
                WorkerError::Data(format!(
                    "{} is missing its {} artifact",
                    joint.id,
                    role.as_str()
                ))
            })?;
        read_blob(config, &artifact.sha256)
    };
    let provenance: JointProvenance = serde_json::from_slice(&load(ArtifactRole::FitResume)?)?;
    let nuisance = serde_json::from_slice(&load(ArtifactRole::ImageNuisance)?)?;
    let pool = crate::pool::build(
        db_pool,
        config,
        &member.body,
        family,
        &member.realization,
        &member.scope,
    )
    .await?;
    let mut members = [(member.clone(), pool)];
    let modes = admit_calibration_pools(&mut members)?;
    let pool = &members[0].1;
    let subject = ModelSubject::BodyRealization {
        realization: member.realization.clone(),
    }
    .key();
    let partition = partition_pool(pool, &subject)?;
    if pool.transforms.version() != joint.input_transform_version
        || membership(pool, &partition)? != provenance.membership
    {
        return Err(WorkerError::Data(format!(
            "{} no longer has the joint revision's evidence or input transform",
            joint.id
        )));
    }
    let training = training_pool(pool, &partition)?;
    let scores = load_consistency_scores(db_pool, &members).await?;
    let roots = roots::load(&training, &scores)?;
    let pools = std::slice::from_ref(&training);
    let params = TrustParams {
        support_sigma_exit: fit_options(config).support_sigma_exit,
        ..TrustParams::default()
    };
    let weighted = weights::weigh_family(pools, &params, &roots.weights, &scores)?;
    let contributors = weights::contributor_index(&training, &scores);
    let target = &joint.target;
    let report = |comparison| ConditionalReplayReport {
        target: target.clone(),
        member: member.realization.clone(),
        joint_revision: joint.id.clone(),
        pooled_cap_bound: provenance.state.pooled_cap,
        comparison,
    };
    let targets = BTreeMap::from([(member.realization.clone(), target.clone())]);
    let partitions =
        BTreeMap::from([((member.body.clone(), member.realization.clone()), partition)]);
    let mut built = build_bodies(
        &members,
        &weighted,
        &contributors,
        &targets,
        &partitions,
        &modes,
    )?;
    if built
        .control
        .get(&member.realization)
        .map(|control| control.fit_rows.as_slice())
        != Some(&provenance.state.fit_rows)
    {
        if provenance.state.pooled_cap == Some(true) {
            return Ok(report(None));
        }
        return Err(WorkerError::Data(format!(
            "{} no longer has the joint revision's ordered fit rows",
            joint.id
        )));
    }
    let calibration = body_pin_from_params(
        &read_body_match_params(config, body)?,
        built
            .modes
            .get_mut(&member.body)
            .expect("member modes accompany its fit rows"),
    )
    .ok_or_else(|| WorkerError::Data(format!("{} has invalid pinned body parameters", joint.id)))?;
    let body_pin = BodyPin::Native(vec![BodyResume {
        id: member.body.clone(),
        state: calibration,
    }]);
    let mut options = hier_options(config, &Lineage::default(), &built.bodies, None, body_pin);
    pins.apply(
        &mut options,
        target,
        &members[0].1,
        &mut built.bodies,
        &built.control,
        contributors.len(),
    )?;
    let input = HierInput {
        families: vec![FamilyData::pinned(target.clone(), look.clone())],
        bodies: built.bodies,
    };
    if let Some(reference) = provenance.state.firmware_reference.clone() {
        options
            .firmware_references
            .insert(member.realization.clone(), reference);
    }
    let mut joint_point = RealizationResume {
        id: member.realization.clone(),
        target: target.clone(),
        state: RealizationWarmStart {
            clip_k: joint.clip_k,
            nuisances: nuisance,
            damping: 1e-3,
            response: provenance.crm,
            coefficients: provenance.state.response_coefficients,
        },
        recipe_fitted: false,
        pinned_look_exclusions: Vec::new(),
    };
    let realization = input
        .bodies
        .iter()
        .flat_map(|body| &body.realizations)
        .find(|realization| realization.id == joint_point.id)
        .expect("replay member");
    options.pinned_native_exposures =
        PinnedNativeExposure::for_member(realization, &joint_point.state)?;
    let fitted = fit_realizations(&input, &options)?;
    let point =
        fitted.state.realizations.first().ok_or_else(|| {
            WorkerError::Data(format!("{subject} produced no fitted realization"))
        })?;
    let parameter_ids = |point: &RealizationResume| {
        point
            .state
            .response
            .as_ref()
            .map(ControlResponseModel::parameter_ids)
            .unwrap_or_default()
    };
    if parameter_ids(&joint_point) != parameter_ids(point)
        || joint_point.state.coefficients.len() != point.state.coefficients.len()
    {
        if provenance.state.pooled_cap == Some(true) {
            return Ok(report(None));
        }
        return Err(WorkerError::Data(format!(
            "{subject} has different CRM coordinates at the two endpoints"
        )));
    }
    joint_point
        .pinned_look_exclusions
        .clone_from(&point.pinned_look_exclusions);
    let conditional_at_joint_nats = realization_objective_nats(
        &input,
        &options,
        std::slice::from_ref(&joint_point),
        FitStage::Native,
    )?;
    let conditional_at_optimum_nats = realization_objective_nats(
        &input,
        &options,
        std::slice::from_ref(point),
        FitStage::Native,
    )?;
    let max_abs = |column: fn(&ImageNuisances) -> f64| {
        joint_point
            .state
            .nuisances
            .iter()
            .zip(&point.state.nuisances)
            .map(|(joint, own)| (column(joint) - column(own)).abs())
            .fold(0.0, f64::max)
    };
    Ok(report(Some(ConditionalReplayComparison {
        native_certified: fitted
            .diagnostics
            .native_body_certificate
            .is_some_and(|report| report.certificate.is_certified_stationary()),
        conditional_at_joint_nats,
        conditional_at_optimum_nats,
        objective_drop_nats: conditional_at_joint_nats - conditional_at_optimum_nats,
        abs_clip_k: (joint_point.state.clip_k - point.state.clip_k).abs(),
        max_abs_image_exposure_ev: max_abs(|p| p.exposure),
        max_abs_image_wb_log_r: max_abs(|p| p.wb_log_r),
        max_abs_image_wb_log_b: max_abs(|p| p.wb_log_b),
        max_abs_response_coefficient: joint_point
            .state
            .coefficients
            .iter()
            .zip(&point.state.coefficients)
            .map(|(joint, own)| (joint - own).abs())
            .fold(0.0, f64::max),
    })))
}
