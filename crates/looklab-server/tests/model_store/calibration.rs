// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{BTreeMap, BTreeSet};

use looklab_publish::InputTransformVersion;
use looklab_schema::{
    CalibrationLane, CalibrationVersionId, CaptureId, ContributionRef, ImageRef,
    InvalidationReason, ModelSubject, PublishedSchemaSnapshot,
};
use model_store::{
    CalibrationBodyPins, CalibrationInputDigest, CalibrationMember, CalibrationPayloadHash,
    CalibrationPinHealth, CalibrationProvenance, EvidenceBlob, NewCalibrationVersion,
    RealizationEstimator, StationarityUpperNats,
};
use sqlx::SqliteConnection;

use super::*;

fn hash(byte: u8) -> Sha256Hex {
    Sha256Hex::from_bytes([byte; 32])
}

fn body_pins(body: &BodyId) -> CalibrationBodyPins {
    CalibrationBodyPins {
        input_transform_version: InputTransformVersion::new(1).unwrap(),
        schema: PublishedSchemaSnapshot::new(body.clone(), 1),
        artifacts: BodyStatePins {
            profile: None,
            input_transform: ArtifactBinding {
                sha256: hash(5),
                role: ArtifactRole::InputTransform,
            },
            body_params: ArtifactBinding {
                sha256: hash(6),
                role: ArtifactRole::BodyRealizationParams,
            },
            gauge: ArtifactBinding {
                sha256: hash(7),
                role: ArtifactRole::Gauge,
            },
        },
    }
}

pub(super) async fn release(
    conn: &mut SqliteConnection,
    lane: CalibrationLane,
    members: BTreeSet<CalibrationMember>,
    evidence: &EvidenceMembership,
    input: u8,
    now: i64,
) -> CalibrationVersionId {
    release_with_dependencies(conn, lane, members, evidence, (&[], &[]), input, now).await
}

async fn release_with_dependencies(
    conn: &mut SqliteConnection,
    lane: CalibrationLane,
    members: BTreeSet<CalibrationMember>,
    evidence: &EvidenceMembership,
    (dependencies, capture_ids): (&[DependencyRef], &[CaptureId]),
    input: u8,
    now: i64,
) -> CalibrationVersionId {
    let bodies: BTreeMap<_, _> = members
        .iter()
        .map(|m| (m.realization.body.clone(), body_pins(&m.realization.body)))
        .collect();
    let mut body_evidence = BTreeMap::<_, model_store::CalibrationBodyEvidence>::new();
    for member in &members {
        body_evidence
            .entry(member.realization.body.clone())
            .or_default()
            .families
            .insert(member.family.clone());
    }
    let sources = test_sources();
    model_store::sync_active_numerical_sources(conn, &sources, now)
        .await
        .expect("activate sources");
    let provenance = CalibrationProvenance {
        sources,
        effective_options: hash(4),
        stationarity_upper: StationarityUpperNats::new(0.0005).expect("certificate"),
        gauge_designation: None,
    };
    let write = NewCalibrationVersion {
        lane,
        members: &members,
        bodies: &bodies,
        body_evidence: &body_evidence,
        input_digest: CalibrationInputDigest(hash(input)),
        payload: CalibrationPayloadHash(hash(9)),
        capture_ids,
        provenance: &provenance,
        evidence,
        dependencies,
    };
    let dependencies: Vec<_> = model_store::calibration_input_dependencies(&write)
        .unwrap()
        .into_iter()
        .collect();
    let snapshot = model_store::observe_dependency_snapshot(conn, &dependencies, now)
        .await
        .expect("snapshot");
    model_store::create_calibration_version(conn, &write, &snapshot, now)
        .await
        .expect("calibration")
}

pub(super) async fn activate(
    conn: &mut SqliteConnection,
    lane: CalibrationLane,
    ids: impl IntoIterator<Item = CalibrationVersionId>,
) {
    assert!(
        model_store::replace_current_calibrations(
            conn,
            lane,
            &BTreeSet::new(),
            &ids.into_iter().collect()
        )
        .await
        .unwrap()
    );
}

#[tokio::test]
async fn calibration_round_trips_capture_ids() {
    let (_dir, pool) = fixture().await;
    family_version(&pool, "classic-chrome", 1).await;
    let mut conn = pool.acquire().await.unwrap();
    let members = BTreeSet::from([CalibrationMember {
        family: family_target(1).family,
        realization: realization(1, "classic_chrome"),
    }]);
    let captures = [
        CaptureId::Image([1; 16]),
        CaptureId::Rerender {
            credential: [2; 16],
            group: [3; 16],
        },
    ];
    let evidence = EvidenceMembership::default();
    let id = release_with_dependencies(
        &mut conn,
        CalibrationLane::Seed,
        members.clone(),
        &evidence,
        (&[], &captures),
        1,
        1,
    )
    .await;
    let release = model_store::calibration_version(&mut conn, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(release.capture_ids.len(), 2);
    for capture in &captures {
        assert!(release.capture_ids.contains(capture));
    }
    let mut changed = captures;
    changed[0] = CaptureId::Image([4; 16]);
    let updated = release_with_dependencies(
        &mut conn,
        CalibrationLane::Seed,
        members,
        &evidence,
        (&[], &changed),
        1,
        2,
    )
    .await;
    assert_ne!(id, updated);
}

#[tokio::test]
async fn removal_of_capture_training_defers_repair_for_every_evidence_loss_reason() {
    let (_dir, pool) = fixture().await;
    family_version(&pool, "classic-chrome", 1).await;
    let mut conn = pool.acquire().await.unwrap();
    let lane = CalibrationLane::Seed;
    let members = BTreeSet::from([CalibrationMember {
        family: family_target(1).family,
        realization: realization(1, "classic_chrome"),
    }]);
    let captures = [
        CaptureId::Image([1; 16]),
        CaptureId::Rerender {
            credential: [2; 16],
            group: [3; 16],
        },
        CaptureId::Rerender {
            credential: [4; 16],
            group: [5; 16],
        },
        CaptureId::Image([6; 16]),
    ];
    let image_edge = |byte| {
        let image = ImageRef::new(uuid::Uuid::from_bytes([byte; 16]).to_string()).unwrap();
        DependencyRef::required(DependencyKind::Image, DependencyTarget::image(&image))
    };
    let contribution = ContributionRef::new(uuid::Uuid::from_bytes([2; 16]).to_string()).unwrap();
    let evidence = EvidenceMembership {
        roles: vec![model_store::EvidenceRoleAssignment {
            contribution: contribution.clone(),
            role: EvidenceRole::Training,
        }],
        ..Default::default()
    };
    let group = EvidenceGroupId::new("rerender-05050505050505050505050505050505").unwrap();
    let edges = [
        image_edge(1),
        DependencyRef::required(
            DependencyKind::Contribution,
            DependencyTarget::contribution(&contribution),
        ),
        model_store::capture_group_dependency(&group).unwrap(),
        image_edge(6),
    ];
    let id = release_with_dependencies(&mut conn, lane, members, &evidence, (&[], &captures), 1, 1)
        .await;
    activate(&mut conn, lane, [id]).await;
    for (index, (dependency, reason)) in edges
        .iter()
        .zip([
            InvalidationReason::Withdrawal,
            InvalidationReason::Exclusion,
            InvalidationReason::EvidenceEligibilityChanged,
            InvalidationReason::EvidenceLoss,
        ])
        .enumerate()
    {
        let now = 2 + index as i64;
        model_store::invalidate(&mut conn, dependency, reason, now)
            .await
            .unwrap();
        assert_eq!(
            model_store::calibration_pin_health(&mut conn, id)
                .await
                .unwrap(),
            CalibrationPinHealth::RetainedEvidence
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT last_removed_at FROM model_calibration_repairs WHERE calibration_id = ?"
            )
            .bind(id.to_hex())
            .fetch_one(&mut *conn)
            .await
            .unwrap(),
            now,
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT calibration_id FROM model_calibration_repairs")
            .fetch_one(&mut *conn)
            .await
            .unwrap(),
        id.to_hex(),
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM model_calibration_pending WHERE generation > consumed_generation"
        )
        .fetch_one(&mut *conn)
        .await
        .unwrap(),
        0,
    );
}

#[tokio::test]
async fn calibration_identity_is_retry_stable_and_current_bindings_are_lane_scoped() {
    let (_dir, pool) = fixture().await;
    family_version(&pool, "classic-chrome", 1).await;
    let target = family_target(1);
    let mut conn = pool.acquire().await.unwrap();
    let camera = realization(1, "classic_chrome").body;
    let qualified = CalibrationLane::Qualified;
    let seed = CalibrationLane::Seed;
    let members = BTreeSet::from([CalibrationMember {
        family: target.family.clone(),
        realization: realization(1, "classic_chrome"),
    }]);
    let evidence = EvidenceMembership::default();
    let older = release(&mut conn, qualified, members.clone(), &evidence, 1, 1).await;
    let snapshot = model_store::calibration_body_state(&mut conn, older, &camera)
        .await
        .unwrap()
        .unwrap();
    let retry = release(&mut conn, qualified, members.clone(), &evidence, 1, 2).await;
    assert_eq!(retry, older);
    assert_eq!(
        model_store::calibration_body_state(&mut conn, retry, &camera)
            .await
            .unwrap(),
        Some(snapshot)
    );
    let isolated = release(&mut conn, seed, members.clone(), &evidence, 1, 3).await;
    assert_ne!(older, isolated);
    let newer = release(&mut conn, qualified, members.clone(), &evidence, 2, 4).await;
    assert_ne!(older, newer);
    let first = model_store::calibration_version(&mut conn, older)
        .await
        .unwrap()
        .unwrap();
    let successor = model_store::calibration_version(&mut conn, newer)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.component_digest, successor.component_digest);
    assert_eq!(
        model_store::calibration_members(&mut conn, older)
            .await
            .unwrap(),
        members
    );
    activate(&mut conn, qualified, [older]).await;
    activate(&mut conn, seed, [isolated]).await;
    assert!(
        model_store::bind_family_calibration(&mut conn, &target, older, 4)
            .await
            .unwrap()
    );
    assert!(
        !model_store::replace_current_calibrations(
            &mut conn,
            qualified,
            &BTreeSet::new(),
            &BTreeSet::from([newer])
        )
        .await
        .unwrap()
    );
    assert!(
        model_store::replace_current_calibrations(
            &mut conn,
            qualified,
            &BTreeSet::from([older]),
            &BTreeSet::from([newer])
        )
        .await
        .unwrap()
    );
    assert_eq!(
        model_store::current_calibration(&mut conn, &camera, qualified)
            .await
            .unwrap(),
        Some(newer)
    );
    assert!(
        !model_store::replace_current_calibrations(
            &mut conn,
            qualified,
            &BTreeSet::from([newer]),
            &BTreeSet::from([newer]),
        )
        .await
        .unwrap()
    );
    assert_eq!(
        model_store::current_calibration(&mut conn, &camera, seed)
            .await
            .unwrap(),
        Some(isolated)
    );
    assert!(
        model_store::bind_family_calibration(&mut conn, &target, older, 5)
            .await
            .unwrap()
    );
    assert!(
        !model_store::bind_family_calibration(&mut conn, &target, newer, 5)
            .await
            .unwrap()
    );
    assert_eq!(
        model_store::family_calibration_pin(&mut conn, &target)
            .await
            .unwrap(),
        Some(older)
    );
}

#[tokio::test]
async fn calibration_component_replacements_cover_entire_merges_and_splits() {
    let (_dir, pool) = fixture().await;
    let mut conn = pool.acquire().await.unwrap();
    let lane = CalibrationLane::Qualified;
    let left_scope = CalibrationMember {
        family: family_target(1).family,
        realization: realization(1, "classic_chrome"),
    };
    let right_scope = CalibrationMember {
        family: looklab_schema::LookId::new("provia").unwrap(),
        realization: BodyRealizationId {
            body: body("fujifilm/x100vi"),
            ..realization(1, "provia")
        },
    };
    let bridge = CalibrationMember {
        family: left_scope.family.clone(),
        realization: BodyRealizationId {
            body: right_scope.realization.body.clone(),
            ..left_scope.realization.clone()
        },
    };
    let evidence = EvidenceMembership::default();
    let left = release(
        &mut conn,
        lane,
        BTreeSet::from([left_scope.clone()]),
        &evidence,
        1,
        1,
    )
    .await;
    let right = release(
        &mut conn,
        lane,
        BTreeSet::from([right_scope.clone()]),
        &evidence,
        1,
        1,
    )
    .await;
    let merged = release(
        &mut conn,
        lane,
        BTreeSet::from([left_scope.clone(), right_scope.clone(), bridge]),
        &evidence,
        1,
        2,
    )
    .await;
    let split = BTreeSet::from([left, right]);
    let combined = BTreeSet::from([merged]);
    activate(&mut conn, lane, split.clone()).await;
    assert!(
        !model_store::replace_current_calibrations(
            &mut conn,
            lane,
            &BTreeSet::from([left]),
            &combined
        )
        .await
        .unwrap()
    );
    assert_eq!(
        model_store::current_calibration(&mut conn, &right_scope.realization.body, lane)
            .await
            .unwrap(),
        Some(right)
    );
    assert!(
        model_store::replace_current_calibrations(&mut conn, lane, &split, &combined)
            .await
            .unwrap()
    );
    for member in [&left_scope, &right_scope] {
        assert_eq!(
            model_store::current_family_calibrations(&mut conn, &member.family, lane)
                .await
                .unwrap(),
            combined
        );
    }
    assert!(
        model_store::replace_current_calibrations(&mut conn, lane, &combined, &split)
            .await
            .unwrap()
    );
    for (member, version) in [(left_scope, left), (right_scope, right)] {
        assert_eq!(
            model_store::current_calibration(&mut conn, &member.realization.body, lane)
                .await
                .unwrap(),
            Some(version)
        );
    }
}

pub(super) async fn revision(
    conn: &mut SqliteConnection,
    subject: &BodyRealizationId,
    target: &FamilyTargetId,
    body_state_version: BodyStateVersion,
    estimator: RealizationEstimator,
    gate: SafetyCheck,
) -> model_store::Result<BodyRealizationVersionId> {
    let (_, version) = model_store::reserve_realization_version(conn, subject, target, 1).await?;
    model_store::insert_realization_revision(
        conn,
        &NewRealizationRevision {
            subject,
            version,
            stage: RealizationStage::Native,
            estimator,
            target,
            body_state_version,
            input_transform_version: 1,
            realization_params_version: 1,
            control_response_version: 1,
            clip_k: 1.0,
            fit_sample_counts: None,
            status: RealizationStatus::Candidate,
            status_reason: None,
            safety: CandidateSafety {
                numerical: SafetyCheck::Passed,
                release_gates: gate,
            },
            artifacts: &[
                ArtifactBinding {
                    sha256: hash(2),
                    role: ArtifactRole::Look,
                },
                ArtifactBinding {
                    sha256: hash(3),
                    role: ArtifactRole::ControlResponse,
                },
            ],
            dependencies: &[],
        },
        1,
    )
    .await?;
    Ok(BodyRealizationVersionId {
        realization: subject.clone(),
        version,
        target: target.clone(),
    })
}

fn bundle_fixture(
    revision: &BodyRealizationVersionId,
    state: BodyStateVersion,
) -> MatchBundleRevision {
    MatchBundleRevision {
        id: MatchBundleRevisionId::from_digest([0; 32]),
        body: revision.realization.body.clone(),
        epoch: revision.realization.epoch,
        schema_snapshot_version: 1,
        input_transform_version: 1,
        body_state_version: state,
        body_realization_params_version: 1,
        sims: vec![BundleSimEntry {
            native_sim: revision.realization.native_sim.clone(),
            realization: RealizationRevisionId::for_version(revision),
            family_version: revision.target.clone(),
            base_artifact: hash(2),
            control_response: hash(3),
            covariance: None,
            control_response_version: 1,
            clip_k: 1.0,
            realization_params_version: 1,
            body_params: Some(hash(6)),
            realization_params: None,
            weights: None,
        }],
        excluded: vec![],
        manifest_hash: MatchBundleRevisionId::from_digest([0; 32]),
        producer: SourceRef::new("worker@1").unwrap(),
        created_at: 0,
    }
    .sealed()
}

async fn bundle(
    conn: &mut SqliteConnection,
    revision: &BodyRealizationVersionId,
    state: BodyStateVersion,
) -> MatchBundleRevisionId {
    let bundle = bundle_fixture(revision, state);
    model_store::insert_bundle_revision(
        conn,
        &NewBundleRevision {
            body: &bundle.body,
            epoch: bundle.epoch.get(),
            manifest: &bundle.manifest(),
            artifacts: &[],
            dependencies: &[],
        },
        0,
    )
    .await
    .expect("bundle")
}

async fn report_at(
    conn: &mut SqliteConnection,
    revision: &BodyRealizationVersionId,
    evaluated_images: Vec<ImageRef>,
) -> ModelReportId {
    let report = pass_report(
        ModelSubject::BodyRealization {
            realization: revision.realization.clone(),
        },
        ModelVersionId::BodyRealization {
            realization: revision.clone(),
        },
        QualificationCapability::ControlsMatching,
        scope("controls", vec![revision.realization.body.clone()]),
    );
    let evidence = EvidenceMembership {
        evaluated_images,
        ..EvidenceMembership::default()
    };
    model_store::insert_report(conn, &report, &[], &[], &evidence, 0)
        .await
        .expect("report")
}

pub(super) async fn holdout_images(conn: &mut SqliteConnection, body: &BodyId) -> [ImageRef; 3] {
    let credential =
        looklab_server::CredentialId::try_from("00000000-0000-4000-8000-000000000003").unwrap();
    let first = (2024_u16, 8_u8);
    let another = (2024_u16, 10_u8);
    sqlx::query("INSERT INTO credentials (id, credential_id, webauthn_credential, tier, roles, reputation, created_at, status)
         VALUES (?, ?, '{}', 'seeder', '[]', 1, 0, 'active')")
        .bind(credential.as_str()).bind(credential.as_str().as_bytes()).execute(&mut *conn).await.unwrap();
    let contribution = looklab_server::ContributionId::new();
    sqlx::query("INSERT INTO contributions
        (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, intent, body_id,
         firmware_version, sim_key, settings, status, created_at)
        VALUES (?, ?, x'00', x'00', 'pow', 'library', 'native', ?, '1.50', 'classic_chrome', '{}', 'pending', 0)")
        .bind(contribution.as_str()).bind(credential.as_str()).bind(body.as_str())
        .execute(&mut *conn).await.unwrap();
    let mut images = Vec::new();
    for (index, (year, month)) in [first, first, another].into_iter().enumerate() {
        let id = uuid::Uuid::new_v4().to_string();
        let samples = [u8::try_from(index).unwrap(); 32];
        sqlx::query("INSERT INTO blobs (hash, ref_count) VALUES (?, 1) ON CONFLICT(hash) DO UPDATE SET ref_count = ref_count + 1")
            .bind(samples.as_slice()).execute(&mut *conn).await.unwrap();
        sqlx::query("INSERT INTO contribution_images (id, contribution_id, samples_hash, n_samples, meta, status)
            VALUES (?, ?, ?, 1, json_object('capture_month', json_object('year', ?, 'month', ?)), 'pending')")
            .bind(&id).bind(contribution.as_str()).bind(samples.as_slice()).bind(i64::from(year)).bind(i64::from(month))
            .execute(&mut *conn).await.unwrap();
        images.push(ImageRef::new(id).unwrap());
    }
    images.try_into().unwrap()
}

#[tokio::test]
async fn seed_camera_claim_requires_independent_units_and_serves_until_a_replacement_passes() {
    let (_dir, pool) = fixture().await;
    let seed = family_target(1);
    let qualified = family_target(2);
    for target in [&seed, &qualified] {
        family_version(&pool, "classic-chrome", target.version.get()).await;
    }
    let body_reali = realization(1, "classic_chrome");
    let mut conn = pool.acquire().await.unwrap();
    let [training, overlap, independent] = holdout_images(&mut conn, &body_reali.body).await;
    let evidence = EvidenceMembership {
        blobs: vec![EvidenceBlob {
            image: training,
            samples_hash: hash(0),
            role: EvidenceRole::Training,
        }],
        ..EvidenceMembership::default()
    };
    let members = BTreeSet::from([CalibrationMember {
        family: seed.family.clone(),
        realization: body_reali.clone(),
    }]);
    let seed_pin = release(
        &mut conn,
        CalibrationLane::Seed,
        members.clone(),
        &evidence,
        30,
        1,
    )
    .await;
    activate(&mut conn, CalibrationLane::Seed, [seed_pin]).await;
    assert!(
        model_store::bind_family_calibration(&mut conn, &seed, seed_pin, 1)
            .await
            .unwrap()
    );
    let seed_state = model_store::calibration_body_state(&mut conn, seed_pin, &body_reali.body)
        .await
        .unwrap()
        .unwrap();
    publishable_target(&pool, &seed).await;
    let fit = revision(
        &mut conn,
        &body_reali,
        &seed,
        seed_state,
        RealizationEstimator::FamilyUpdate,
        SafetyCheck::Passed,
    )
    .await
    .unwrap();
    let old = RealizationRevisionId::for_version(&fit);
    let overlap_report = report_at(&mut conn, &fit, vec![overlap]).await;
    let independent_report = report_at(&mut conn, &fit, vec![independent.clone()]).await;
    let scope = scope("controls", vec![body_reali.body.clone()]).key();
    let subject = SubjectKey::for_realization(&body_reali);
    let source = test_sources();
    let job = JobId::new();
    running_job(&pool, &job).await;
    let overlap_snapshot = selection_snapshot(&mut conn, &old, Some(&overlap_report)).await;
    let selection = RealizationSelection {
        subject: &subject,
        sources: &source,
        expected_anchor: None,
        use_: ProjectionUse::QualifiedMatch,
        capability: QualificationCapability::ControlsMatching,
        scope_key: &scope,
        revision: &old,
        target: &seed,
        report: Some(&overlap_report),
        supersedes: &[],
        expected: ExpectedSelection::Absent,
        lease: JobLease {
            job: &job,
            attempts: 1,
        },
        snapshot: &overlap_snapshot,
        observed_pending: PendingGeneration::new(0),
    };
    assert_eq!(
        model_store::select_realization(&mut conn, &selection, 1)
            .await
            .unwrap(),
        SelectionOutcome::Rejected(
            model_store::SelectionRejection::CalibrationHoldoutNotIndependent(overlap_report)
        )
    );
    let snapshot = selection_snapshot(&mut conn, &old, Some(&independent_report)).await;
    assert_eq!(
        model_store::select_realization(
            &mut conn,
            &RealizationSelection {
                report: Some(&independent_report),
                snapshot: &snapshot,
                ..selection
            },
            1
        )
        .await
        .unwrap(),
        SelectionOutcome::Selected
    );

    let next_pin = release(
        &mut conn,
        CalibrationLane::Qualified,
        members,
        &evidence,
        31,
        2,
    )
    .await;
    activate(&mut conn, CalibrationLane::Qualified, [next_pin]).await;
    assert!(
        model_store::bind_family_calibration(&mut conn, &qualified, next_pin, 2)
            .await
            .unwrap()
    );
    assert_eq!(
        model_store::advance_family_head(
            &mut conn,
            &FamilyAdvance {
                family: &qualified.family,
                sources: &source,
                expected_anchor: None,
                expected: seed.version,
                target: &qualified,
                safety: CandidateSafety {
                    numerical: SafetyCheck::Passed,
                    release_gates: SafetyCheck::Passed
                },
                source_limited: false,
                report: None,
                dependencies: &[],
                lease: JobLease {
                    job: &job,
                    attempts: 1
                },
                snapshot: &[],
                observed_pending: PendingGeneration::new(0),
            },
            2
        )
        .await
        .unwrap(),
        FamilySelectionOutcome::Selected,
    );
    model_store::record_target_eligibility(&mut conn, &eligible_target(&qualified), 2)
        .await
        .unwrap();
    let state = model_store::calibration_body_state(&mut conn, next_pin, &body_reali.body)
        .await
        .unwrap()
        .unwrap();
    let fit = revision(
        &mut conn,
        &body_reali,
        &qualified,
        state,
        RealizationEstimator::FamilyUpdate,
        SafetyCheck::Passed,
    )
    .await
    .unwrap();
    let new = RealizationRevisionId::for_version(&fit);
    assert_eq!(
        model_store::current_projection(
            &mut conn,
            &subject,
            selection.use_,
            selection.capability,
            &scope
        )
        .await
        .unwrap()
        .unwrap()
        .selected_report,
        Some(independent_report)
    );
    let successor = report_at(&mut conn, &fit, vec![independent]).await;
    let snapshot = selection_snapshot(&mut conn, &new, Some(&successor)).await;
    assert_eq!(
        model_store::select_realization(
            &mut conn,
            &RealizationSelection {
                revision: &new,
                target: &qualified,
                report: Some(&successor),
                snapshot: &snapshot,
                expected: ExpectedSelection::Selected(SelectionRef {
                    revision: &old,
                    report: Some(&independent_report)
                }),
                ..selection
            },
            2
        )
        .await
        .unwrap(),
        SelectionOutcome::Selected
    );
    assert_eq!(
        model_store::current_projection(
            &mut conn,
            &subject,
            selection.use_,
            selection.capability,
            &scope
        )
        .await
        .unwrap()
        .unwrap()
        .selected_report,
        Some(successor)
    );
}

#[tokio::test]
async fn an_identity_merge_invalidates_holdout_reports_but_defers_calibration_repair() {
    let (_dir, pool) = fixture().await;
    family_version(&pool, "classic-chrome", 1).await;
    let target = family_target(1);
    let camera = realization(1, "classic_chrome");
    let identity = |credential| {
        let reference = looklab_schema::IdentityResolutionRef::new(credential).unwrap();
        DependencyRef::required(
            DependencyKind::IdentityResolution,
            DependencyTarget::identity_resolution(&reference),
        )
    };
    let training = identity("credit-training");
    let held_out = identity("credit-holdout");
    let evidence = EvidenceMembership {
        blobs: vec![EvidenceBlob {
            image: ImageRef::new("training-render").unwrap(),
            samples_hash: hash(8),
            role: EvidenceRole::Training,
        }],
        ..EvidenceMembership::default()
    };
    let mut conn = pool.acquire().await.unwrap();
    let lane = CalibrationLane::Qualified;
    let id = release_with_dependencies(
        &mut conn,
        lane,
        BTreeSet::from([CalibrationMember {
            family: target.family.clone(),
            realization: camera.clone(),
        }]),
        &evidence,
        (std::slice::from_ref(&training), &[]),
        1,
        1,
    )
    .await;
    activate(&mut conn, lane, [id]).await;
    assert!(
        model_store::bind_family_calibration(&mut conn, &target, id, 1)
            .await
            .unwrap()
    );
    let before = model_store::calibration_version(&mut conn, id)
        .await
        .unwrap();
    let state = model_store::calibration_body_state(&mut conn, id, &camera.body)
        .await
        .unwrap()
        .unwrap();
    let fit = revision(
        &mut conn,
        &camera,
        &target,
        state,
        RealizationEstimator::FamilyUpdate,
        SafetyCheck::Passed,
    )
    .await
    .unwrap();
    let report = pass_report(
        ModelSubject::BodyRealization {
            realization: camera.clone(),
        },
        ModelVersionId::BodyRealization { realization: fit },
        QualificationCapability::ControlsMatching,
        scope("controls", vec![camera.body.clone()]),
    );
    let report = model_store::insert_report(
        &mut conn,
        &report,
        std::slice::from_ref(&held_out),
        &[],
        &EvidenceMembership::default(),
        1,
    )
    .await
    .unwrap();
    assert!(
        model_store::report_applicable(&mut conn, &report)
            .await
            .unwrap()
    );
    let snapshot = model_store::dependency_snapshot(&mut conn, std::slice::from_ref(&training))
        .await
        .unwrap();
    for dependency in [&training, &held_out] {
        model_store::invalidate(&mut conn, dependency, InvalidationReason::IdentityMerge, 2)
            .await
            .unwrap();
    }
    assert!(
        !model_store::report_applicable(&mut conn, &report)
            .await
            .unwrap()
    );
    assert_eq!(
        model_store::current_calibration(&mut conn, &camera.body, lane)
            .await
            .unwrap(),
        Some(id),
    );
    assert_eq!(
        model_store::calibration_pin_health(&mut conn, id)
            .await
            .unwrap(),
        CalibrationPinHealth::Current
    );
    assert_eq!(
        model_store::calibration_version(&mut conn, id)
            .await
            .unwrap(),
        before
    );
    assert_ne!(
        model_store::dependency_snapshot(&mut conn, &[training])
            .await
            .unwrap(),
        snapshot,
    );
    let repaired: Vec<String> =
        sqlx::query_scalar("SELECT calibration_id FROM model_calibration_repairs")
            .fetch_all(&mut *conn)
            .await
            .unwrap();
    assert_eq!(repaired, [id.to_hex()]);
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM model_calibration_pending WHERE generation > dispatched_generation",
    )
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(pending, 0);
    let family = SubjectKey::for_family(&target.family);
    assert!(
        model_store::pending_generation(&mut conn, &family)
            .await
            .unwrap()
            .get()
            > 0
    );
}

#[tokio::test]
async fn withdrawn_calibration_training_is_discoverable_without_withdrawing_consumers() {
    let (_dir, pool) = fixture().await;
    family_version(&pool, "classic-chrome", 1).await;
    let target = family_target(1);
    let subject = realization(1, "classic_chrome");
    let image = ImageRef::new("native-image").unwrap();
    let capture = EvidenceGroupId::new("native-capture").unwrap();
    let evidence = EvidenceMembership {
        blobs: vec![EvidenceBlob {
            image: image.clone(),
            samples_hash: hash(8),
            role: EvidenceRole::Training,
        }],
        groups: vec![EvidenceGroup {
            group: capture.clone(),
            role: EvidenceRole::Training,
        }],
        ..EvidenceMembership::default()
    };
    let mut conn = pool.acquire().await.unwrap();
    let lane = CalibrationLane::Qualified;
    let id = release(
        &mut conn,
        lane,
        BTreeSet::from([CalibrationMember {
            family: target.family.clone(),
            realization: subject.clone(),
        }]),
        &evidence,
        1,
        1,
    )
    .await;
    activate(&mut conn, lane, [id]).await;
    assert!(
        model_store::bind_family_calibration(&mut conn, &target, id, 1)
            .await
            .unwrap()
    );
    publishable_target(&pool, &target).await;
    assert!(
        model_store::calibration_trained_on_group(&mut conn, id, &capture)
            .await
            .unwrap()
    );
    let state = model_store::calibration_body_state(&mut conn, id, &subject.body)
        .await
        .unwrap()
        .unwrap();
    let fit = revision(
        &mut conn,
        &subject,
        &target,
        state,
        RealizationEstimator::FamilyUpdate,
        SafetyCheck::Passed,
    )
    .await
    .unwrap();
    let [_, _, independent] = holdout_images(&mut conn, &subject.body).await;
    let report = report_at(&mut conn, &fit, vec![independent]).await;
    let bundle = bundle(&mut conn, &fit, state).await;
    let revision_id = RealizationRevisionId::for_version(&fit);
    let snapshot = selection_snapshot(&mut conn, &revision_id, Some(&report)).await;
    let job = JobId::new();
    running_job(&pool, &job).await;
    let scope_key = scope("controls", vec![subject.body.clone()]).key();
    let subject_key = SubjectKey::for_realization(&subject);
    let selection = RealizationSelection {
        subject: &subject_key,
        sources: &test_sources(),
        expected_anchor: None,
        use_: ProjectionUse::QualifiedMatch,
        capability: QualificationCapability::ControlsMatching,
        scope_key: &scope_key,
        revision: &revision_id,
        target: &target,
        report: Some(&report),
        supersedes: &[],
        expected: ExpectedSelection::Absent,
        lease: JobLease {
            job: &job,
            attempts: 1,
        },
        snapshot: &snapshot,
        observed_pending: PendingGeneration::new(0),
    };
    assert_eq!(
        model_store::select_realization(&mut conn, &selection, 1)
            .await
            .unwrap(),
        SelectionOutcome::Selected
    );
    let image = DependencyRef::required(DependencyKind::Image, DependencyTarget::image(&image));
    model_store::invalidate(&mut conn, &image, InvalidationReason::Withdrawal, 2)
        .await
        .unwrap();
    let repairs: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT calibration_id, first_removed_at, last_removed_at FROM model_calibration_repairs",
    )
    .fetch_all(&mut *conn)
    .await
    .expect("calibration repair");
    assert_eq!(repairs, vec![(id.to_hex(), 2, 2)]);
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM model_calibration_pending WHERE generation > consumed_generation",
    )
    .fetch_one(&mut *conn)
    .await
    .expect("immediate calibration work");
    assert_eq!(pending, 0);
    assert_eq!(
        model_store::calibration_pin_health(&mut conn, id)
            .await
            .unwrap(),
        CalibrationPinHealth::RetainedEvidence
    );
    assert!(
        model_store::report_applicable(&mut conn, &report)
            .await
            .unwrap()
    );
    assert_eq!(
        model_store::applicability(
            &mut conn,
            &subject_key,
            selection.use_,
            selection.capability,
            &scope_key,
        )
        .await
        .unwrap(),
        Applicability::Current
    );
    assert_eq!(
        model_store::select_realization(
            &mut conn,
            &RealizationSelection {
                expected: ExpectedSelection::Selected(SelectionRef {
                    revision: &revision_id,
                    report: Some(&report)
                }),
                ..selection
            },
            2,
        )
        .await
        .unwrap(),
        SelectionOutcome::Rejected(model_store::SelectionRejection::TargetIneligible(
            target.clone()
        ))
    );
    assert_eq!(
        model_store::select_realization(
            &mut conn,
            &RealizationSelection {
                use_: ProjectionUse::ExperimentalMatch,
                scope_key: &ScopeKey::all(),
                report: None,
                ..selection
            },
            2,
        )
        .await
        .unwrap(),
        SelectionOutcome::Selected
    );
    assert!(
        model_store::replace_current_calibrations(
            &mut conn,
            lane,
            &BTreeSet::from([id]),
            &BTreeSet::new()
        )
        .await
        .unwrap()
    );
    let consumers = model_store::calibration_consumers(&mut conn, &image)
        .await
        .unwrap();
    let expected = model_store::CalibrationConsumers {
        targets: BTreeSet::from([target]),
        realizations: BTreeSet::from([RealizationRevisionId::for_version(&fit)]),
        reports: BTreeSet::from([report]),
        bundles: BTreeSet::from([bundle]),
    };
    assert_eq!(consumers.get(&id), Some(&expected));
    for artifact in [hash(9), hash(6)] {
        assert!(
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM blob_references WHERE hash = ?)"
            )
            .bind(artifact.to_hex())
            .fetch_one(&mut *conn)
            .await
            .unwrap()
        );
    }
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM blob_references WHERE hash = ?)"
        )
        .bind(hash(8).to_hex())
        .fetch_one(&mut *conn)
        .await
        .unwrap()
    );
    let transform = transform_dependency();
    assert_eq!(
        model_store::calibration_consumers(&mut conn, &transform)
            .await
            .unwrap()
            .get(&id),
        Some(&expected)
    );
    model_store::invalidate(&mut conn, &transform, InvalidationReason::EvidenceLoss, 3)
        .await
        .unwrap();
    assert_eq!(
        model_store::calibration_pin_health(&mut conn, id)
            .await
            .unwrap(),
        CalibrationPinHealth::Unusable
    );
    assert!(
        !model_store::report_applicable(&mut conn, &report)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn correcting_a_transform_fences_and_expedites_its_active_calibration() {
    let (_dir, pool) = fixture().await;
    let subject = realization(1, "classic_chrome");
    let lane = CalibrationLane::Qualified;
    let mut conn = pool.acquire().await.unwrap();
    let id = release(
        &mut conn,
        lane,
        BTreeSet::from([CalibrationMember {
            family: family_target(1).family,
            realization: subject.clone(),
        }]),
        &EvidenceMembership::default(),
        1,
        1,
    )
    .await;
    activate(&mut conn, lane, [id]).await;
    model_store::invalidate(
        &mut conn,
        &transform_dependency(),
        InvalidationReason::TransformReinterpretation,
        2,
    )
    .await
    .expect("transform replacement");
    assert_eq!(
        model_store::current_calibration(&mut conn, &subject.body, lane)
            .await
            .unwrap(),
        None
    );
    let pending: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT body, lane, generation FROM model_calibration_pending WHERE generation > consumed_generation",
    )
    .fetch_all(&mut *conn)
    .await
    .expect("immediate calibration work");
    assert_eq!(
        pending,
        vec![(subject.body.to_string(), lane.as_str().to_owned(), 1)]
    );
    let dispatch_at: i64 = sqlx::query_scalar(
        "SELECT run_after FROM jobs WHERE kind = 'nightly_refit' AND status = 'queued'",
    )
    .fetch_one(&mut *conn)
    .await
    .expect("dispatcher work");
    assert_eq!(dispatch_at, 2);
}

#[tokio::test]
async fn schema_reinterpretation_refits_only_families_not_covered_by_expedited_calibration() {
    let (_dir, pool) = fixture().await;
    let covered = family_target(1);
    let uncovered = FamilyTargetId {
        family: looklab_schema::LookId::new("provia").unwrap(),
        version: covered.version,
    };
    for target in [&covered, &uncovered] {
        family_version(&pool, target.family.as_str(), 1).await;
    }
    let realization = realization(1, "classic_chrome");
    let body = &realization.body;
    let lane = CalibrationLane::Qualified;
    let mut conn = pool.acquire().await.unwrap();
    let id = release(
        &mut conn,
        lane,
        BTreeSet::from([CalibrationMember {
            family: covered.family.clone(),
            realization: realization.clone(),
        }]),
        &EvidenceMembership::default(),
        1,
        1,
    )
    .await;
    activate(&mut conn, lane, [id]).await;
    let schemas = [1, 2].map(|version| {
        DependencyRef::required(
            DependencyKind::Schema,
            DependencyTarget::schema(body, version),
        )
    });
    for target in [&covered, &uncovered] {
        let report = pass_report(
            ModelSubject::SharedFamily {
                family: target.family.clone(),
            },
            ModelVersionId::SharedFamily {
                target: target.clone(),
            },
            QualificationCapability::NativePrediction,
            scope("native", vec![body.clone()]),
        );
        model_store::insert_report(
            &mut conn,
            &report,
            &schemas,
            &[],
            &EvidenceMembership::default(),
            1,
        )
        .await
        .expect("family dependency");
    }
    model_store::register_subject(
        &mut conn,
        &ModelSubject::BodyRealization {
            realization: realization.clone(),
        },
        1,
    )
    .await
    .unwrap();
    model_store::invalidate_schema_versions(
        &mut conn,
        body,
        &[],
        InvalidationReason::SchemaReinterpretation,
        2,
    )
    .await
    .expect("schema replacement");
    assert_eq!(
        model_store::current_calibration(&mut conn, body, lane)
            .await
            .unwrap(),
        None
    );
    let work: Vec<(String, i64)> = sqlx::query_as(
        "SELECT subject_key, generation FROM model_pending_work ORDER BY subject_key",
    )
    .fetch_all(&mut *conn)
    .await
    .unwrap();
    let mut expected = vec![
        (
            SubjectKey::for_family(&uncovered.family)
                .as_str()
                .to_owned(),
            1,
        ),
        (
            SubjectKey::for_realization(&realization)
                .as_str()
                .to_owned(),
            1,
        ),
    ];
    expected.sort();
    assert_eq!(work, expected);
    let generation: i64 = sqlx::query_scalar(
        "SELECT generation FROM model_calibration_pending WHERE body = ? AND lane = ?",
    )
    .bind(body.as_str())
    .bind(lane.as_str())
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(generation, 1);
}

#[tokio::test]
async fn photo_loss_withdraws_the_claim_only_if_the_report_used_qualifying_evidence() {
    let (_dir, pool) = fixture().await;
    family_version(&pool, "classic-chrome", 1).await;
    let target = family_target(1);
    let subject = realization(1, "classic_chrome");
    let report = pass_report(
        ModelSubject::SharedFamily {
            family: target.family.clone(),
        },
        ModelVersionId::SharedFamily { target },
        QualificationCapability::NativePrediction,
        scope("native", vec![subject.body]),
    );
    let training = ImageRef::new("training-photo").unwrap();
    let held_out = ImageRef::new("held-out-photo").unwrap();
    let dependencies = [&training, &held_out].map(|image| {
        DependencyRef::required(DependencyKind::Image, DependencyTarget::image(image))
    });
    let evidence = EvidenceMembership {
        blobs: vec![
            EvidenceBlob {
                image: training,
                samples_hash: hash(7),
                role: EvidenceRole::Training,
            },
            EvidenceBlob {
                image: held_out.clone(),
                samples_hash: hash(8),
                role: EvidenceRole::Assessment,
            },
        ],
        evaluated_images: vec![held_out],
        ..EvidenceMembership::default()
    };
    let mut conn = pool.acquire().await.unwrap();
    let report = model_store::insert_report(&mut conn, &report, &dependencies, &[], &evidence, 1)
        .await
        .expect("report");
    model_store::invalidate(
        &mut conn,
        &dependencies[0],
        InvalidationReason::Withdrawal,
        2,
    )
    .await
    .expect("training loss");
    assert!(
        model_store::report_applicable(&mut conn, &report)
            .await
            .unwrap()
    );
    assert!(
        !model_store::report_current(&mut conn, &report)
            .await
            .unwrap()
    );

    model_store::invalidate(
        &mut conn,
        &dependencies[1],
        InvalidationReason::Withdrawal,
        3,
    )
    .await
    .expect("held-out loss");
    assert!(
        !model_store::report_applicable(&mut conn, &report)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_calibrated_member_never_falls_back_to_a_conditional_fit() {
    let (_dir, pool) = fixture().await;
    family_version(&pool, "classic-chrome", 1).await;
    let target = family_target(1);
    let subject = realization(1, "classic_chrome");
    let nonmember = realization(2, "classic_chrome");
    let lane = CalibrationLane::Qualified;
    let mut conn = pool.acquire().await.unwrap();
    let id = release(
        &mut conn,
        lane,
        BTreeSet::from([CalibrationMember {
            family: target.family.clone(),
            realization: subject.clone(),
        }]),
        &EvidenceMembership::default(),
        1,
        1,
    )
    .await;
    activate(&mut conn, lane, [id]).await;
    assert!(
        model_store::bind_family_calibration(&mut conn, &target, id, 1)
            .await
            .unwrap()
    );
    let state = model_store::calibration_body_state(&mut conn, id, &subject.body)
        .await
        .unwrap()
        .unwrap();
    assert!(
        revision(
            &mut conn,
            &subject,
            &target,
            state,
            RealizationEstimator::ComponentJoint,
            SafetyCheck::Passed
        )
        .await
        .is_err()
    );
    let legacy = ensure_body_state(&mut conn, &subject.body).await;
    assert!(
        revision(
            &mut conn,
            &subject,
            &target,
            legacy,
            RealizationEstimator::FamilyUpdate,
            SafetyCheck::Passed
        )
        .await
        .is_err()
    );
    let conditional = revision(
        &mut conn,
        &subject,
        &target,
        state,
        RealizationEstimator::Conditional,
        SafetyCheck::Passed,
    )
    .await
    .unwrap();
    let independent = revision(
        &mut conn,
        &nonmember,
        &target,
        state,
        RealizationEstimator::Conditional,
        SafetyCheck::Passed,
    )
    .await
    .unwrap();
    let conditional_id = RealizationRevisionId::for_version(&conditional);
    let independent_id = RealizationRevisionId::for_version(&independent);
    assert!(
        model_store::realization_estimator_superseded(&mut conn, &conditional_id)
            .await
            .unwrap()
    );
    assert!(
        !model_store::realization_estimator_superseded(&mut conn, &independent_id)
            .await
            .unwrap()
    );
    let uncovered = BodyRealizationId {
        body: body("fujifilm/x100vi"),
        ..subject.clone()
    };
    let uncalibrated = ensure_body_state(&mut conn, &uncovered.body).await;
    assert!(
        revision(
            &mut conn,
            &uncovered,
            &target,
            uncalibrated,
            RealizationEstimator::Conditional,
            SafetyCheck::Passed
        )
        .await
        .is_err()
    );
    let experimental = release(
        &mut conn,
        CalibrationLane::Experimental,
        BTreeSet::from([CalibrationMember {
            family: target.family.clone(),
            realization: uncovered.clone(),
        }]),
        &EvidenceMembership::default(),
        1,
        2,
    )
    .await;
    let experimental_state =
        model_store::calibration_body_state(&mut conn, experimental, &uncovered.body)
            .await
            .unwrap()
            .unwrap();
    let experimental_fit = revision(
        &mut conn,
        &uncovered,
        &target,
        experimental_state,
        RealizationEstimator::Conditional,
        SafetyCheck::Passed,
    )
    .await
    .unwrap();
    assert!(
        !model_store::realization_estimator_superseded(
            &mut conn,
            &RealizationRevisionId::for_version(&experimental_fit)
        )
        .await
        .unwrap()
    );
    assert_eq!(
        model_store::family_calibration_pin(&mut conn, &target)
            .await
            .unwrap(),
        Some(id)
    );
    let held = revision(
        &mut conn,
        &subject,
        &target,
        state,
        RealizationEstimator::FamilyUpdate,
        SafetyCheck::Failed,
    )
    .await
    .unwrap();
    assert_eq!(
        model_store::realization_revision(&mut conn, &RealizationRevisionId::for_version(&held))
            .await
            .unwrap()
            .unwrap()
            .estimator,
        RealizationEstimator::FamilyUpdate
    );
    let conditional_bundle = bundle(&mut conn, &conditional, state).await;
    sqlx::query(
        "INSERT INTO model_current_projections
         (subject_key, \"use\", capability, scope_key, selected_candidate_kind, selected_candidate_id,
          selected_candidate_target, selected_candidate_version, pending_generation, applicability, updated_at)
         VALUES (?, 'experimental_match', 'native_prediction', 'all', 'body_realization', ?, ?, ?, 0, 'current', 0)",
    ).bind(SubjectKey::for_realization(&subject).as_str()).bind(conditional_id.as_str())
        .bind(target.to_key()).bind(i64::from(conditional.version.get())).execute(&mut *conn).await.unwrap();
    sqlx::query(
        "INSERT INTO model_bundle_current (body, epoch, \"use\", bundle_id, applicability, updated_at)
         VALUES (?, 1, 'experimental_match', ?, 'current', 0)",
    ).bind(subject.body.as_str()).bind(conditional_bundle.to_hex()).execute(&mut *conn).await.unwrap();
    assert_eq!(
        model_store::applicability(
            &mut conn,
            &SubjectKey::for_realization(&subject),
            ProjectionUse::ExperimentalMatch,
            QualificationCapability::NativePrediction,
            &ScopeKey::all()
        )
        .await
        .unwrap(),
        Applicability::Invalidated {
            reason: InvalidationReason::Superseded
        }
    );
    assert_eq!(
        model_store::current_bundles(&mut conn).await.unwrap()[0].applicability,
        Applicability::Invalidated {
            reason: InvalidationReason::Superseded
        }
    );
}

#[tokio::test]
async fn calibration_migration_preserves_legacy_estimators_reports_and_bundle_bytes() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let migrations = sqlx::migrate!("./migrations");
    for migration in migrations
        .iter()
        .filter(|migration| migration.version <= 41)
    {
        sqlx::raw_sql(&migration.sql).execute(&pool).await.unwrap();
    }
    family_version(&pool, "classic-chrome", 1).await;
    let target = family_target(1);
    let subject = realization(1, "classic_chrome");
    let mut conn = pool.acquire().await.unwrap();
    model_store::sync_active_numerical_sources(&mut conn, &test_sources(), 0)
        .await
        .unwrap();
    let state = ensure_body_state(&mut conn, &subject.body).await;
    let (joint_id, version) =
        model_store::reserve_realization_version(&mut conn, &subject, &target, 1)
            .await
            .unwrap();
    let joint = BodyRealizationVersionId {
        realization: subject.clone(),
        version,
        target: target.clone(),
    };
    let key = SubjectKey::for_realization(&subject);
    sqlx::query(
        "INSERT INTO model_realization_revisions
         (id, subject_key, body, version, family, target_version, body_state_version,
          input_transform_version, realization_params_version, control_response_version,
          clip_k, status, numerical, release_gates, created_at, estimator)
         VALUES (?, ?, ?, ?, ?, ?, ?, 1, 1, 1, 1.0, 'candidate', 'passed', 'passed', 1, 'component_joint')",
    )
    .bind(joint_id.as_str())
    .bind(key.as_str())
    .bind(subject.body.as_str())
    .bind(i64::from(version.get()))
    .bind(target.family.as_str())
    .bind(i64::from(target.version.get()))
    .bind(i64::from(state.get()))
    .execute(&mut *conn)
    .await.unwrap();
    for (artifact, role) in [
        (hash(2), ArtifactRole::Look),
        (hash(3), ArtifactRole::ControlResponse),
    ] {
        sqlx::query(
            "INSERT INTO model_artifact_bindings (owner_kind, owner_id, artifact_sha256, role, created_at)
             VALUES ('realization_revision', ?, ?, ?, 1)",
        )
        .bind(joint_id.as_str()).bind(artifact.to_hex()).bind(role.as_str())
        .execute(&mut *conn).await.unwrap();
    }
    model_store::release_reserved_version(&mut conn, &key)
        .await
        .unwrap();
    let (conditional_id, conditional_version) =
        model_store::reserve_realization_version(&mut conn, &subject, &target, 1)
            .await
            .unwrap();
    // Migration 41 predates the realization sample-count column.
    sqlx::query(
        "INSERT INTO model_realization_revisions
         (id, subject_key, body, version, family, target_version, body_state_version,
          input_transform_version, realization_params_version, control_response_version,
          clip_k, status, numerical, release_gates, created_at, estimator)
         SELECT ?, subject_key, body, ?, family, target_version, body_state_version,
                input_transform_version, realization_params_version, control_response_version,
                clip_k, status, numerical, release_gates, created_at, 'conditional'
         FROM model_realization_revisions WHERE id = ?",
    )
    .bind(conditional_id.as_str())
    .bind(i64::from(conditional_version.get()))
    .bind(joint_id.as_str())
    .execute(&mut *conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO model_artifact_bindings (owner_kind, owner_id, artifact_sha256, role, created_at)
         SELECT owner_kind, ?, artifact_sha256, role, created_at FROM model_artifact_bindings
         WHERE owner_kind = 'realization_revision' AND owner_id = ?",
    )
    .bind(conditional_id.as_str())
    .bind(joint_id.as_str())
    .execute(&mut *conn)
    .await.unwrap();
    for dependency in [
        DependencyRef::required(
            DependencyKind::FamilyVersion,
            DependencyTarget::family_version(&target),
        ),
        DependencyRef::required(
            DependencyKind::BodyState,
            DependencyTarget::body_state(&subject.body, state),
        ),
    ] {
        let generation = model_store::register_dependency(&mut conn, &dependency, 1)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO model_dependencies
             (owner_kind, owner_id, kind, target, required, generation)
             VALUES ('realization_revision', ?, ?, ?, 1, ?)",
        )
        .bind(conditional_id.as_str())
        .bind(dependency.kind.as_str())
        .bind(dependency.target.as_str())
        .bind(i64::try_from(generation).unwrap())
        .execute(&mut *conn)
        .await
        .unwrap();
    }
    model_store::record_subject_revision(
        &mut conn,
        &key,
        conditional_version.get(),
        model_store::SubjectRevisionRole::Native,
        None,
        None,
        1,
    )
    .await
    .unwrap();
    model_store::release_reserved_version(&mut conn, &key)
        .await
        .unwrap();
    let legacy_report = pass_report(
        ModelSubject::BodyRealization {
            realization: subject.clone(),
        },
        ModelVersionId::BodyRealization {
            realization: joint.clone(),
        },
        QualificationCapability::ControlsMatching,
        scope("controls", vec![subject.body.clone()]),
    );
    let report = ModelReportId::from_digest([12; 32]);
    sqlx::query(
        "INSERT INTO model_reports
         (id, subject_key, candidate_kind, candidate_id, candidate_target, candidate_version,
          capability, scope_key, scope, rule_revision, fitter, evaluator, model, probe_set,
          effective_options, partition_policy, assessment_seeds, evidence_membership, outcome,
          metrics, supported_mask, limitations, evidence_requests, created_at)
         VALUES (?, ?, 'body_realization', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0)",
    )
    .bind(report.to_hex())
    .bind(key.as_str())
    .bind(joint_id.as_str())
    .bind(target.to_key())
    .bind(i64::from(version.get()))
    .bind(legacy_report.capability.as_str())
    .bind(legacy_report.scope.key().as_str())
    .bind(serde_json::to_string(&legacy_report.scope).unwrap())
    .bind(legacy_report.provenance.rule_revision.as_str())
    .bind(legacy_report.provenance.fitter.as_str())
    .bind(legacy_report.provenance.evaluator.as_str())
    .bind(legacy_report.provenance.model.as_str())
    .bind(legacy_report.provenance.probe_set.as_str())
    .bind(legacy_report.provenance.effective_options.to_hex())
    .bind(legacy_report.provenance.partition_policy.to_hex())
    .bind(serde_json::to_string(&legacy_report.provenance.assessment_seeds).unwrap())
    .bind(serde_json::to_string(&EvidenceMembership::default()).unwrap())
    .bind(legacy_report.outcome.as_str())
    .bind(serde_json::to_string(&legacy_report.metrics).unwrap())
    .bind(serde_json::to_string(&legacy_report.supported_mask).unwrap())
    .bind(serde_json::to_string(&legacy_report.limitations).unwrap())
    .bind(serde_json::to_string(&legacy_report.evidence_requests).unwrap())
    .execute(&mut *conn)
    .await
    .unwrap();
    for dependency in [
        DependencyRef::required(
            DependencyKind::RealizationRevision,
            DependencyTarget::realization_revision(&joint_id),
        ),
        DependencyRef::required(
            DependencyKind::FamilyVersion,
            DependencyTarget::family_version(&target),
        ),
    ] {
        let generation = model_store::register_dependency(&mut conn, &dependency, 0)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO model_dependencies
             (owner_kind, owner_id, kind, target, required, generation)
             VALUES ('report', ?, ?, ?, 1, ?)",
        )
        .bind(report.to_hex())
        .bind(dependency.kind.as_str())
        .bind(dependency.target.as_str())
        .bind(i64::try_from(generation).unwrap())
        .execute(&mut *conn)
        .await
        .unwrap();
    }
    let legacy_bundle = bundle_fixture(&joint, state);
    let bundle = legacy_bundle.id;
    let bytes = legacy_bundle.manifest();
    sqlx::query(
        "INSERT INTO model_bundle_revisions (id, body, epoch, manifest, created_at)
         VALUES (?, ?, ?, ?, 0)",
    )
    .bind(bundle.to_hex())
    .bind(subject.body.as_str())
    .bind(i64::from(legacy_bundle.epoch.get()))
    .bind(&bytes)
    .execute(&mut *conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO model_bundle_revision_realizations (bundle_id, realization_id) VALUES (?, ?)",
    )
    .bind(bundle.to_hex())
    .bind(joint_id.as_str())
    .execute(&mut *conn)
    .await
    .unwrap();
    for dependency in [
        DependencyRef::required(
            DependencyKind::BodyState,
            DependencyTarget::body_state(&subject.body, state),
        ),
        DependencyRef::required(
            DependencyKind::RealizationRevision,
            DependencyTarget::realization_revision(&joint_id),
        ),
    ] {
        let generation = model_store::register_dependency(&mut conn, &dependency, 0)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO model_dependencies
             (owner_kind, owner_id, kind, target, required, generation)
             VALUES ('bundle_revision', ?, ?, ?, 1, ?)",
        )
        .bind(bundle.to_hex())
        .bind(dependency.kind.as_str())
        .bind(dependency.target.as_str())
        .bind(i64::try_from(generation).unwrap())
        .execute(&mut *conn)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO model_bundle_current (body, epoch, \"use\", bundle_id, applicability, updated_at)
         VALUES (?, 1, 'experimental_match', ?, 'current', 0)",
    )
    .bind(subject.body.as_str()).bind(bundle.to_hex()).execute(&mut *conn).await.unwrap();
    let publication = sqlx::query_scalar::<_, i64>("SELECT generation FROM publication")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    for migration in migrations.iter().filter(|migration| migration.version > 41) {
        let mut tx = sqlx::Acquire::begin(&mut *conn).await.unwrap();
        sqlx::raw_sql(&migration.sql)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    for (id, estimator) in [
        (&joint_id, RealizationEstimator::ComponentJoint),
        (&conditional_id, RealizationEstimator::Conditional),
    ] {
        let revision = model_store::realization_revision(&mut conn, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(revision.estimator, estimator);
        assert_eq!(revision.fit_sample_counts, None);
    }
    assert!(
        !model_store::realization_estimator_superseded(&mut conn, &joint_id)
            .await
            .unwrap()
    );
    assert!(
        model_store::realization_estimator_superseded(&mut conn, &conditional_id)
            .await
            .unwrap()
    );
    assert!(
        model_store::report_applicable(&mut conn, &report)
            .await
            .unwrap()
    );
    assert_eq!(
        model_store::report(&mut conn, &report)
            .await
            .unwrap()
            .unwrap()
            .report,
        legacy_report
    );
    assert_eq!(
        model_store::bundle_revision(&mut conn, &bundle)
            .await
            .unwrap()
            .unwrap()
            .manifest,
        bytes
    );
    let served = model_store::current_bundle_sims(&mut conn).await.unwrap();
    assert_eq!(served.len(), 1);
    assert_eq!(served[0].selection.bundle, bundle);
    assert_eq!(served[0].subject, SubjectKey::for_realization(&subject));
    assert!(
        revision(
            &mut conn,
            &subject,
            &target,
            state,
            RealizationEstimator::ComponentJoint,
            SafetyCheck::Passed,
        )
        .await
        .is_err()
    );
    assert_eq!(
        model_store::family_calibration_pin(&mut conn, &target)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT generation FROM publication")
            .fetch_one(&mut *conn)
            .await
            .unwrap(),
        publication
    );
    assert!(
        sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(&mut *conn)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        sqlx::query("INSERT INTO model_bundle_revision_realizations VALUES (?, 'missing')")
            .bind(bundle.to_hex())
            .execute(&mut *conn)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM model_realization_revisions WHERE id = ?")
            .bind(joint_id.as_str())
            .execute(&mut *conn)
            .await
            .is_err()
    );
}
