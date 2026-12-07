// SPDX-License-Identifier: AGPL-3.0-or-later
//! Weighting, cap and duplicate rules.

mod common;

use std::collections::BTreeMap;

use common::*;
use looklab_meta::{ExposureTime, FocalLength, RawSerial, SanitizedMetadata, SerialHmacKey};
use looklab_trust::{
    CapReason, CaptureTuple, CredentialId, EffectiveContributorId, LookWeightReport, Region,
    RegionCoverage, SerialLink, Standing, TrustParams, resolve_effective_contributors, weight_body,
    weight_look,
};
use looklab_upload::{ContributionKind, Intent};

#[test]
fn shared_caps_do_not_give_merged_credentials_more_weight() {
    use looklab_schema::{BodyRealizationId, ControlEpochId, SimKey};
    use looklab_trust::weight::shared::{SharedWeightImage, SharedWeightStage, weight_shared};
    use looklab_upload::{BodyId, LookSlug};

    let subjects = ["astia", "velvia", "provia"].map(|sim| BodyRealizationId {
        body: BodyId::new("fujifilm/x-t4").unwrap(),
        epoch: ControlEpochId::new(1),
        native_sim: SimKey::new(sim).unwrap(),
    });
    let families = subjects
        .each_ref()
        .map(|subject| LookSlug::new(subject.native_sim.as_str()).unwrap());
    let params = params();
    let mut rows: Vec<_> = [(1, 1.0), (2, 0.1), (3, 0.1)]
        .into_iter()
        .enumerate()
        .map(|(index, (credential, evidence))| {
            let image = ImageBuilder::new(families[index].as_str(), credential)
                .standing(Standing::Seeder)
                .evidence(evidence)
                .build();
            SharedWeightImage {
                image,
                subject: &subjects[index],
                family: &families[index],
                shared_contributor: contributor(credential),
                capture: None,
                shadow_evidence: evidence,
            }
        })
        .collect();
    let weighed = |rows: &[SharedWeightImage<'_>]| {
        weight_shared(&params, rows, &BTreeMap::new(), SharedWeightStage::Native)
            .expect("feasible caps")
            .into_iter()
            .map(|entry| (entry.weight.id, entry.weight.total))
            .collect::<BTreeMap<_, _>>()
    };
    let separate = weighed(&rows);
    assert!(separate[&rows[0].image.id] > 0.0);
    assert!(separate[&rows[0].image.id] < rows[0].image.raw_weight(&params));
    rows[1].shared_contributor = rows[0].shared_contributor;
    let merged = weighed(&rows);
    for row in &rows[..2] {
        assert!(merged[&row.image.id] <= separate[&row.image.id] + 1e-12);
    }
    assert_eq!(merged[&rows[2].image.id], separate[&rows[2].image.id]);
}

#[test]
fn family_raw_cap_binds_inside_the_body_raw_cap() {
    use looklab_schema::{BodyRealizationId, ControlEpochId, SimKey};
    use looklab_trust::weight::shared::{
        SharedCapture, SharedWeightImage, SharedWeightStage, weight_shared,
    };
    use looklab_upload::{BodyId, LookSlug};

    let subjects = [(1, "astia"), (2, "astia"), (1, "velvia"), (3, "astia")].map(|(epoch, sim)| {
        BodyRealizationId {
            body: BodyId::new("fujifilm/x-t4").unwrap(),
            epoch: ControlEpochId::new(epoch),
            native_sim: SimKey::new(sim).unwrap(),
        }
    });
    let astia = LookSlug::new("astia").unwrap();
    let velvia = LookSlug::new("velvia").unwrap();
    let rows: Vec<_> = [
        (
            "raw-epoch-one",
            &astia,
            ContributionKind::Library,
            Some(SharedCapture([1; 16])),
        ),
        (
            "raw-epoch-two",
            &astia,
            ContributionKind::Library,
            Some(SharedCapture([1; 16])),
        ),
        (
            "raw-velvia",
            &velvia,
            ContributionKind::Chart,
            Some(SharedCapture([1; 16])),
        ),
        ("independent", &astia, ContributionKind::Library, None),
    ]
    .into_iter()
    .zip(&subjects)
    .map(
        |((name, family, kind, capture), subject)| SharedWeightImage {
            image: ImageBuilder::new(name, 1)
                .standing(Standing::Seeder)
                .kind(kind)
                .build(),
            subject,
            family,
            shared_contributor: contributor(1),
            capture,
            shadow_evidence: 1.0,
        },
    )
    .collect();
    let params = params();
    let native = weight_shared(&params, &rows, &BTreeMap::new(), SharedWeightStage::Native)
        .expect("native caps");
    let published = weight_shared(
        &params,
        &rows,
        &BTreeMap::new(),
        SharedWeightStage::Published,
    )
    .expect("published caps");
    let by_id = |report: &[looklab_trust::weight::shared::SharedImageWeight]| {
        report
            .iter()
            .map(|row| (row.weight.id.clone(), (row.weight.total, row.pooled_cap)))
            .collect::<BTreeMap<_, _>>()
    };
    let native = by_id(&native);
    let published = by_id(&published);
    let family_repeats = |weights: &BTreeMap<_, _>| {
        rows[..2]
            .iter()
            .map(|row| weights[&row.image.id])
            .collect::<Vec<_>>()
    };
    let native_repeats = family_repeats(&native);
    assert!(
        native_repeats
            .iter()
            .all(|(total, cap)| *total > 0.0 && *cap)
    );
    let one_capture = rows[0].image.raw_weight(&params);
    assert!(
        (native_repeats.iter().map(|(total, _)| total).sum::<f64>() - one_capture).abs() < 1e-12
    );
    assert!(
        family_repeats(&published)
            .iter()
            .map(|(total, _)| total)
            .sum::<f64>()
            > one_capture
    );
    assert_eq!(native[&rows[3].image.id], (one_capture, false));
}

fn has_reason(report: &looklab_trust::CapReport, reason: CapReason) -> bool {
    report
        .reductions
        .iter()
        .any(|reduction| reduction.reason == reason)
}

fn contributor_totals(report: &LookWeightReport) -> BTreeMap<EffectiveContributorId, f64> {
    let mut totals: BTreeMap<EffectiveContributorId, f64> = BTreeMap::new();
    for image in &report.images {
        *totals.entry(image.contributor).or_insert(0.0) += image.total;
    }
    totals
}

fn credential_total(report: &LookWeightReport, credential: u128) -> f64 {
    report
        .images
        .iter()
        .filter(|image| image.credential == common::credential(credential))
        .map(|image| image.total)
        .sum()
}

fn assert_look_caps(report: &LookWeightReport, params: &TrustParams) {
    for region in &report.regions {
        if region.trusted <= 0.0 {
            continue;
        }
        assert!(
            region.new <= params.new_group_cap * region.total + 1e-9,
            "region {}: new {} exceeds the group cap of total {}",
            region.region,
            region.new,
            region.total
        );
    }
    let share = looklab_trust::look_contributor_cap(params, report.contributors);
    for (contributor, total) in contributor_totals(report) {
        assert!(
            total <= share * report.total + 1e-9,
            "contributor {contributor}: {total} exceeds {share} of {}",
            report.total
        );
    }
}

fn fixture_params() -> TrustParams {
    TrustParams {
        base_library: 0.25,
        base_rerender: 1.0,
        base_pattern: 1.0,
        base_gradient: 1.0,
        base_chart: 2.0,
        tier_factor_new: 1.0,
        tier_factor_trusted: 2.0,
        reputation_min: 0.2,
        reputation_max: 1.5,
        new_group_cap: 0.3,
        contributor_cap_factor: 2.0,
        look_contributor_cap_floor: 0.05,
        body_contributor_cap_floor: 0.2,
        diminishing_scale: 20.0,
        ..TrustParams::default()
    }
}

#[test]
fn new_tier_group_allows_exactly_thirty_percent() {
    let mut images = Vec::new();
    for index in 0..7u128 {
        images.push(
            ImageBuilder::new(&format!("trusted-{index}"), index + 1)
                .standing(Standing::Endorsed)
                .build(),
        );
    }
    for index in 0..6u128 {
        images.push(
            ImageBuilder::new(&format!("new-{index}"), index + 20)
                .standing(Standing::New)
                .build(),
        );
    }
    let report = weight_look(&params(), &look_input_with(images, &[]));

    let region_weights = &report.regions[0];
    assert!((region_weights.trusted - 14.0).abs() < 1e-12);
    assert!((region_weights.new - 6.0).abs() < 1e-12);
    assert!((region_weights.total - 20.0).abs() < 1e-12);
    assert!(!has_reason(&report.caps, CapReason::NewTierGroupCap));
}

#[test]
fn new_tier_group_caps_above_thirty_percent() {
    let mut images = Vec::new();
    for index in 0..6u128 {
        images.push(
            ImageBuilder::new(&format!("trusted-{index}"), index + 1)
                .standing(Standing::Endorsed)
                .build(),
        );
    }
    for index in 0..8u128 {
        images.push(
            ImageBuilder::new(&format!("new-{index}"), index + 20)
                .standing(Standing::New)
                .build(),
        );
    }
    let report = weight_look(&params(), &look_input_with(images, &[]));

    let region_weights = &report.regions[0];
    assert!((region_weights.trusted - 12.0).abs() < 1e-12);
    assert!((region_weights.new - 12.0 * 0.3 / 0.7).abs() < 1e-12);
    assert!(has_reason(&report.caps, CapReason::NewTierGroupCap));
}

#[test]
fn reputation_does_not_lift_new_tier_weight_past_the_group_cap() {
    let mut images = Vec::new();
    for index in 0..4u128 {
        images.push(
            ImageBuilder::new(&format!("trusted-{index}"), index + 1)
                .standing(Standing::Endorsed)
                .build(),
        );
    }
    for index in 0..8u128 {
        images.push(
            ImageBuilder::new(&format!("new-{index}"), index + 20)
                .standing(Standing::New)
                .reputation(1.5)
                .capture(vec![index as u8])
                .build(),
        );
    }
    let params = fixture_params();
    let report = weight_look(&params, &look_input_with(images, &[(region(), 1.0)]));

    let region_weights = &report.regions[0];
    let ratio = params.new_group_cap / (1.0 - params.new_group_cap);
    let expected_trusted = 1.0
        + report
            .images
            .iter()
            .filter(|image| image.id.as_str().starts_with("trusted-"))
            .map(|image| image.raw)
            .sum::<f64>();
    assert!((region_weights.trusted - expected_trusted).abs() < 1e-12);
    assert!(region_weights.new <= ratio * region_weights.trusted + 1e-9);
    assert!(has_reason(&report.caps, CapReason::NewTierGroupCap));
    for image in report
        .images
        .iter()
        .filter(|image| image.id.as_str().starts_with("trusted-"))
    {
        assert!(
            (image.total - image.raw).abs() < 1e-12,
            "{} was reduced",
            image.id
        );
    }
    assert_look_caps(&report, &params);
}

#[test]
fn group_and_contributor_caps_both_hold_without_reducing_trusted_weight() {
    let mut images = Vec::new();
    for index in 0..6u128 {
        images.push(
            ImageBuilder::new(&format!("trusted-{index}"), index + 1)
                .standing(Standing::Endorsed)
                .build(),
        );
    }
    for index in 0..10u8 {
        images.push(
            ImageBuilder::new(&format!("new-{index}"), 100)
                .standing(Standing::New)
                .capture(vec![index])
                .build(),
        );
    }
    let params = fixture_params();
    let report = weight_look(&params, &look_input_with(images, &[(region(), 0.0)]));

    let region_weights = &report.regions[0];
    let ratio = params.new_group_cap / (1.0 - params.new_group_cap);
    let expected_trusted: f64 = report
        .images
        .iter()
        .filter(|image| image.id.as_str().starts_with("trusted-"))
        .map(|image| image.raw)
        .sum();
    assert!((region_weights.trusted - expected_trusted).abs() < 1e-12);
    assert!(region_weights.new <= ratio * region_weights.trusted + 1e-9);
    assert!(has_reason(&report.caps, CapReason::NewTierGroupCap));
    assert!(has_reason(&report.caps, CapReason::ContributorCap));
    let share = looklab_trust::look_contributor_cap(&params, report.contributors);
    let contributor_total = contributor_totals(&report)[&contributor(100)];
    assert!(contributor_total <= share * report.total + 1e-9);
    for image in report
        .images
        .iter()
        .filter(|image| image.id.as_str().starts_with("trusted-"))
    {
        assert!(
            (image.total - image.raw).abs() < 1e-12,
            "{} was reduced",
            image.id
        );
    }
    assert_look_caps(&report, &params);
}

#[test]
fn new_tier_data_defines_a_region_without_trusted_data() {
    let images = vec![
        ImageBuilder::new("a", 1).standing(Standing::New).build(),
        ImageBuilder::new("b", 2).standing(Standing::New).build(),
    ];
    let input = looklab_trust::LookWeightInput {
        images,
        anchored_weight: Default::default(),
        rooted: false,
    };
    let report = weight_look(&params(), &input);

    assert!(report.regions[0].provisional);
    assert!((report.regions[0].new - 2.0).abs() < 1e-12);
    assert!((weight(&report, "a") - 1.0).abs() < 1e-12);
}

#[test]
fn diminishing_returns_follow_the_documented_curve() {
    let mut images = Vec::new();
    for index in 0..5u8 {
        images.push(
            ImageBuilder::new(&format!("image-{index}"), 1)
                .capture(vec![index])
                .build(),
        );
    }
    let report = weight_look(&params(), &look_input(images));
    let scale = params().diminishing_scale;

    for index in 0..5usize {
        let expected = 1.0 / (1.0 + index as f64 / scale).sqrt();
        let id = format!("image-{index}");
        assert!(
            (weight(&report, id.as_str()) - expected).abs() < 1e-12,
            "{id}: expected {expected}, got {}",
            weight(&report, id.as_str())
        );
    }
    assert!(has_reason(
        &report.caps,
        CapReason::DiminishingReturns { position: 1 }
    ));
}

#[test]
fn per_contributor_cap_is_two_over_n() {
    let mut images = Vec::new();
    for index in 0..19u128 {
        images.push(
            ImageBuilder::new(&format!("single-{index}"), index + 1)
                .standing(Standing::Endorsed)
                .capture(vec![index as u8])
                .build(),
        );
    }
    for index in 0..5u8 {
        images.push(
            ImageBuilder::new(&format!("big-{index}"), 100)
                .standing(Standing::Endorsed)
                .capture(vec![20 + index])
                .build(),
        );
    }
    let report = weight_look(&params(), &look_input_with(images, &[]));

    assert_eq!(report.contributors, 20);
    let share = looklab_trust::look_contributor_cap(&params(), 20);
    assert!((share - 0.1).abs() < 1e-12);
    let total = contributor_totals(&report)[&contributor(100)];
    assert!((total - share * report.total).abs() < 1e-9);
    assert_look_caps(&report, &params());
}

#[test]
fn per_contributor_cap_floor_applies_in_a_large_pool() {
    let mut images = Vec::new();
    for index in 0..44u128 {
        images.push(
            ImageBuilder::new(&format!("single-{index}"), index + 1)
                .standing(Standing::Endorsed)
                .capture(vec![index as u8])
                .build(),
        );
    }
    for index in 0..5u8 {
        images.push(
            ImageBuilder::new(&format!("big-{index}"), 100)
                .standing(Standing::Endorsed)
                .capture(vec![100 + index])
                .build(),
        );
    }
    let report = weight_look(&params(), &look_input_with(images, &[]));

    assert_eq!(report.contributors, 45);
    assert!((looklab_trust::look_contributor_cap(&params(), 45) - 0.05).abs() < 1e-12);
    let total = contributor_totals(&report)[&contributor(100)];
    assert!((total - 0.05 * report.total).abs() < 1e-9);
    assert_look_caps(&report, &params());
}

#[test]
fn water_filling_converges_with_multiple_capped_contributors() {
    let mut images = Vec::new();
    for index in 0..18u128 {
        images.push(
            ImageBuilder::new(&format!("single-{index}"), index + 1)
                .standing(Standing::Endorsed)
                .capture(vec![index as u8])
                .build(),
        );
    }
    for (credential, offset) in [(100u128, 0u8), (101, 10)] {
        for index in 0..5u8 {
            images.push(
                ImageBuilder::new(&format!("heavy-{credential}-{index}"), credential)
                    .standing(Standing::Endorsed)
                    .capture(vec![20 + offset + index])
                    .build(),
            );
        }
    }
    let report = weight_look(&params(), &look_input_with(images, &[]));

    assert_eq!(report.contributors, 20);
    let share = looklab_trust::look_contributor_cap(&params(), 20);
    let totals = contributor_totals(&report);
    for credential_id in [100u128, 101] {
        let total = totals[&contributor(credential_id)];
        assert!((total - share * report.total).abs() < 1e-9);
    }
    assert_look_caps(&report, &params());
}

#[test]
fn small_pools_get_generous_caps() {
    let mut images = Vec::new();
    for index in 0..2u128 {
        images.push(
            ImageBuilder::new(&format!("single-{index}"), index + 1)
                .standing(Standing::Endorsed)
                .capture(vec![index as u8])
                .build(),
        );
    }
    for index in 0..4u8 {
        images.push(
            ImageBuilder::new(&format!("big-{index}"), 100)
                .standing(Standing::Endorsed)
                .capture(vec![20 + index])
                .build(),
        );
    }
    let report = weight_look(&params(), &look_input_with(images, &[]));

    assert_eq!(report.contributors, 3);
    assert!((looklab_trust::look_contributor_cap(&params(), 3) - 2.0 / 3.0).abs() < 1e-12);
    assert!(!has_reason(&report.caps, CapReason::ContributorCap));
}

#[test]
fn caps_are_achievable_for_an_extreme_pool() {
    let mut images = Vec::new();
    for index in 0..30u128 {
        images.push(
            ImageBuilder::new(&format!("single-{index}"), index + 1)
                .standing(Standing::Endorsed)
                .capture(vec![index as u8])
                .build(),
        );
    }
    for index in 0..30u8 {
        images.push(
            ImageBuilder::new(&format!("big-{index}"), 100)
                .standing(Standing::Endorsed)
                .capture(vec![100 + index])
                .build(),
        );
    }
    let report = weight_look(&params(), &look_input_with(images, &[]));

    assert!(report.total > 0.0);
    assert!(has_reason(&report.caps, CapReason::ContributorCap));
    assert_look_caps(&report, &params());
}

#[test]
fn provisional_label_follows_effective_contributors() {
    let unrooted = |count: u128| {
        let mut images = Vec::new();
        for index in 0..count {
            images.push(
                ImageBuilder::new(&format!("image-{index}"), index + 1)
                    .standing(Standing::Endorsed)
                    .build(),
            );
        }
        weight_look(
            &params(),
            &looklab_trust::LookWeightInput {
                images,
                anchored_weight: Default::default(),
                rooted: false,
            },
        )
    };

    assert!(unrooted(19).provisional);
    assert!(!unrooted(20).provisional);

    let mut images = Vec::new();
    for index in 0..20u128 {
        images.push(
            ImageBuilder::new(&format!("image-{index}"), index + 1)
                .standing(Standing::Endorsed)
                .build(),
        );
    }
    let mut first = images[0].clone();
    first.contributor = contributor(2);
    images[0] = first;
    let merged = weight_look(
        &params(),
        &looklab_trust::LookWeightInput {
            images,
            anchored_weight: Default::default(),
            rooted: false,
        },
    );
    assert_eq!(merged.contributors, 19);
    assert!(merged.provisional);
}

#[test]
fn lower_standing_credential_loses_weight_first() {
    let mut images = Vec::new();
    for index in 0..19u128 {
        images.push(
            ImageBuilder::new(&format!("other-{index}"), index + 1)
                .standing(Standing::Endorsed)
                .build(),
        );
    }
    images.push(
        ImageBuilder::new("new-a", 100)
            .contributor(100)
            .standing(Standing::New)
            .capture(vec![0])
            .build(),
    );
    images.push(
        ImageBuilder::new("new-b", 101)
            .contributor(100)
            .standing(Standing::New)
            .capture(vec![1])
            .build(),
    );
    images.push(
        ImageBuilder::new("trusted-a", 100)
            .standing(Standing::Endorsed)
            .capture(vec![2])
            .build(),
    );
    images.push(
        ImageBuilder::new("trusted-b", 102)
            .contributor(100)
            .standing(Standing::Endorsed)
            .capture(vec![3])
            .build(),
    );
    let report = weight_look(&params(), &look_input_with(images, &[]));

    let share = looklab_trust::look_contributor_cap(&params(), report.contributors);
    assert!((weight(&report, "new-a")).abs() < 1e-12);
    assert!(weight(&report, "new-b") > 0.0);
    assert!(weight(&report, "new-b") < 1.0);
    assert!(weight(&report, "trusted-a") > 0.0);
    assert!(weight(&report, "trusted-b") > 0.0);
    let merged_total: f64 = ["new-a", "new-b", "trusted-a", "trusted-b"]
        .iter()
        .map(|id| weight(&report, *id))
        .sum();
    assert!((merged_total - share * report.total).abs() < 1e-9);
    assert_look_caps(&report, &params());
}

#[test]
fn honest_duplicates_merge_into_one_weight() {
    let images = vec![
        ImageBuilder::new("first", 1)
            .capture(b"same".to_vec())
            .build(),
        ImageBuilder::new("second", 1)
            .capture(b"same".to_vec())
            .build(),
        ImageBuilder::new("third", 1)
            .capture(b"z-other".to_vec())
            .build(),
    ];
    let report = weight_look(&params(), &look_input(images));

    assert!(
        report
            .images
            .iter()
            .all(|image| image.id.as_str() != "second"),
        "the merged duplicate leaves no entry of its own"
    );
    assert!(has_reason(&report.caps, CapReason::DuplicateMerge));
    let merged = report
        .images
        .iter()
        .find(|image| image.duplicates == 2)
        .expect("one entry absorbed the duplicate");
    assert!((merged.total - 1.0).abs() < 1e-12);
}

#[test]
fn same_capture_different_contributors_are_not_duplicates() {
    let images = vec![
        ImageBuilder::new("first", 1)
            .capture(b"same".to_vec())
            .build(),
        ImageBuilder::new("second", 2)
            .capture(b"same".to_vec())
            .build(),
    ];
    let report = weight_look(&params(), &look_input(images));
    assert!(weight(&report, "first") > 0.0);
    assert!(weight(&report, "second") > 0.0);
    for id in ["first", "second"] {
        let image = report
            .images
            .iter()
            .find(|image| image.id.as_str() == id)
            .expect("image is in the report");
        assert!(
            (image.total - image.raw).abs() < 1e-12,
            "{id} was down-weighted"
        );
    }
    assert!(!has_reason(&report.caps, CapReason::DuplicateMerge));
}

#[test]
fn recipe_images_get_zero_look_weight() {
    let target = looklab_upload::LookSlug::new("classic-chrome").expect("valid slug");
    let images = vec![
        ImageBuilder::new("native", 1).build(),
        ImageBuilder::new("recipe", 2)
            .kind(ContributionKind::Chart)
            .intent(Intent::Recipe {
                target_look: target.clone(),
            })
            .build(),
    ];
    let report = weight_look(&params(), &look_input(images));

    assert!((weight(&report, "recipe")).abs() < 1e-12);
    assert!(weight(&report, "native") > 0.0);
    let reduction = report
        .caps
        .reductions
        .iter()
        .find(|reduction| reduction.reason == CapReason::RecipeChannel)
        .expect("recipe exclusion is reported");
    assert_eq!(
        reduction.image.as_ref().map(|id| id.as_str()),
        Some("recipe")
    );

    let partition = looklab_trust::partition_stages([(
        looklab_trust::ImageRef::new("recipe"),
        Intent::Recipe {
            target_look: target,
        },
    )]);
    assert_eq!(partition.recipe.len(), 1);
    assert!(partition.native.is_empty());
}

#[test]
fn body_weighting_includes_recipe_images() {
    let target = looklab_upload::LookSlug::new("classic-chrome").expect("valid slug");
    let images = vec![
        ImageBuilder::new("native", 1).build(),
        ImageBuilder::new("recipe", 2)
            .kind(ContributionKind::Chart)
            .intent(Intent::Recipe {
                target_look: target,
            })
            .build(),
    ];
    let report = weight_body(&params(), &body_input(images));

    let recipe = report
        .images
        .iter()
        .find(|image| image.id.as_str() == "recipe")
        .expect("recipe image is weighted for body parameters");
    assert!(recipe.final_weight > 0.0);
    assert!(
        !report
            .caps
            .reductions
            .iter()
            .any(|reduction| reduction.reason == CapReason::RecipeChannel)
    );
}

#[test]
fn card_images_get_zero_weight_in_looks_and_bodies() {
    let tag = looklab_upload::parse_render_tag(
        "looklab-card/1 fw=acme-sim/2.0.1 look=provia@1.0.0 cid=0123456789abcdef",
    )
    .expect("render tag");
    let declaration = looklab_upload::CardDeclaration::tagged(tag);
    let images = vec![
        ImageBuilder::new("native", 1).build(),
        ImageBuilder::new("card", 2)
            .kind(ContributionKind::Chart)
            .intent(Intent::Card(declaration.clone()))
            .build(),
    ];

    let report = weight_look(&params(), &look_input(images.clone()));
    assert!((weight(&report, "card")).abs() < 1e-12);
    assert!(weight(&report, "native") > 0.0);
    let reduction = report
        .caps
        .reductions
        .iter()
        .find(|reduction| reduction.reason == CapReason::CardChannel)
        .expect("card exclusion is reported");
    assert_eq!(reduction.image.as_ref().map(|id| id.as_str()), Some("card"));

    let report = weight_body(&params(), &body_input(images));
    let card = report
        .images
        .iter()
        .find(|image| image.id.as_str() == "card")
        .expect("card image stays in the report");
    assert!(card.final_weight.abs() < 1e-12);
    assert!(report.total > 0.0);

    let partition = looklab_trust::partition_stages([(
        looklab_trust::ImageRef::new("card"),
        Intent::Card(declaration),
    )]);
    assert_eq!(partition.card.len(), 1);
    assert!(partition.native.is_empty());
    assert!(partition.recipe.is_empty());
}

#[test]
fn weight_components_multiply_in_the_documented_order() {
    let image = ImageBuilder::new("chart", 1)
        .kind(ContributionKind::Chart)
        .evidence(0.25)
        .standing(Standing::Endorsed)
        .reputation(1.5)
        .build();
    let report = weight_look(&params(), &look_input(vec![image]));
    let expected = 2.0 * 0.25 * 2.0 * 1.5;
    assert!((weight(&report, "chart") - expected).abs() < 1e-12);
}

#[test]
fn body_contributor_cap_is_continuous() {
    let mut images = Vec::new();
    for index in 0..4u128 {
        images.push(
            ImageBuilder::new(&format!("single-{index}"), index + 1)
                .standing(Standing::Endorsed)
                .capture(vec![index as u8])
                .build(),
        );
    }
    for index in 0..10u8 {
        images.push(
            ImageBuilder::new(&format!("big-{index}"), 100)
                .standing(Standing::Endorsed)
                .capture(vec![20 + index])
                .build(),
        );
    }
    let input = looklab_trust::BodyWeightInput {
        images,
        anchored_weight: 0.0,
        rooted: true,
    };
    let report = weight_body(&params(), &input);

    assert_eq!(report.contributors, 5);
    let share = looklab_trust::body_contributor_cap(&params(), 5);
    assert!((share - 0.4).abs() < 1e-12);
    let mut totals: BTreeMap<EffectiveContributorId, f64> = BTreeMap::new();
    for image in &report.images {
        *totals.entry(image.contributor).or_insert(0.0) += image.final_weight;
    }
    let total = totals[&contributor(100)];
    assert!((total - share * report.total).abs() < 1e-9);
}

#[test]
fn body_group_cap_bounds_new_tier_chart_claims() {
    let mut images = Vec::new();
    for index in 0..4u128 {
        images.push(
            ImageBuilder::new(&format!("trusted-{index}"), index + 1)
                .kind(ContributionKind::Chart)
                .standing(Standing::Endorsed)
                .build(),
        );
    }
    for index in 0..8u128 {
        images.push(
            ImageBuilder::new(&format!("claim-{index}"), index + 20)
                .kind(ContributionKind::Chart)
                .standing(Standing::New)
                .capture(vec![index as u8])
                .build(),
        );
    }
    let params = fixture_params();
    let report = weight_body(
        &params,
        &looklab_trust::BodyWeightInput {
            images,
            anchored_weight: 2.0,
            rooted: true,
        },
    );

    let expected_trusted = 2.0
        + report
            .images
            .iter()
            .filter(|image| image.id.as_str().starts_with("trusted-"))
            .map(|image| image.raw)
            .sum::<f64>();
    let trusted_total: f64 = 2.0
        + report
            .images
            .iter()
            .filter(|image| image.id.as_str().starts_with("trusted-"))
            .map(|image| image.final_weight)
            .sum::<f64>();
    let claim_total: f64 = report
        .images
        .iter()
        .filter(|image| image.id.as_str().starts_with("claim-"))
        .map(|image| image.final_weight)
        .sum();
    let ratio = params.new_group_cap / (1.0 - params.new_group_cap);
    assert!((trusted_total - expected_trusted).abs() < 1e-12);
    assert!(claim_total <= ratio * trusted_total + 1e-9);
    assert!(has_reason(&report.caps, CapReason::NewTierGroupCap));
    for image in report
        .images
        .iter()
        .filter(|image| image.id.as_str().starts_with("trusted-"))
    {
        assert!(
            (image.final_weight - image.raw).abs() < 1e-12,
            "{} was reduced",
            image.id
        );
    }
}

#[test]
fn region_grid_boundaries() {
    let low = Region::from_probe(-12.0, 0.0).expect("probe in range");
    assert_eq!((low.hue(), low.exposure()), (0, 0));
    let high = Region::from_probe(6.0, 359.9).expect("probe in range");
    assert_eq!((high.hue(), high.exposure()), (11, 5));
    let boundary = Region::from_probe(-9.0, 30.0).expect("probe in range");
    assert_eq!((boundary.hue(), boundary.exposure()), (1, 1));
    assert!(Region::from_probe(6.5, 0.0).is_err());
    assert!(Region::from_probe(0.0, f64::NAN).is_err());
}

#[test]
fn coverage_shares_normalize() {
    let first = Region::new(0, 0).expect("cell");
    let second = Region::new(1, 0).expect("cell");
    let coverage =
        RegionCoverage::from_shares([(first, 3.0), (second, 1.0)]).expect("positive shares");
    assert!((coverage.share(first) - 0.75).abs() < 1e-12);
    assert!((coverage.share(second) - 0.25).abs() < 1e-12);
    assert!(RegionCoverage::from_shares([(first, 0.0)]).is_err());
    assert!(RegionCoverage::from_shares([(first, -1.0)]).is_err());
}

#[test]
fn weight_image_raw_weight_matches_components() {
    let image = ImageBuilder::new("i", 1)
        .kind(ContributionKind::Library)
        .evidence(0.5)
        .standing(Standing::Endorsed)
        .reputation(0.8)
        .build();
    let expected = 0.25 * 0.5 * 2.0 * 0.8;
    assert!((image.raw_weight(&params()) - expected).abs() < 1e-12);
}

#[test]
fn serial_merge_does_not_raise_another_credentials_weight() {
    let trusted = ImageBuilder::new("trusted", 1).standing(Standing::Endorsed);
    let first = ImageBuilder::new("first", 10)
        .standing(Standing::New)
        .capture(b"a".to_vec());
    let second = ImageBuilder::new("second", 11)
        .standing(Standing::New)
        .capture(b"b".to_vec());
    let third = ImageBuilder::new("third", 12)
        .standing(Standing::New)
        .capture(b"c".to_vec());

    let separate = weight_look(
        &params(),
        &look_input_with(
            vec![
                trusted.clone().build(),
                first.clone().build(),
                second.clone().build(),
                third.clone().build(),
            ],
            &[],
        ),
    );
    let merged = weight_look(
        &params(),
        &look_input_with(
            vec![
                trusted.build(),
                first.contributor(100).build(),
                second.contributor(100).build(),
                third.build(),
            ],
            &[],
        ),
    );

    for credential_id in [10u128, 11] {
        let before = credential_total(&separate, credential_id);
        let after = credential_total(&merged, credential_id);
        assert!(
            after <= before + 1e-12,
            "credential {credential_id}: merged {after} > separate {before}"
        );
    }
    assert!(
        (credential_total(&merged, 12) - credential_total(&separate, 12)).abs() < 1e-12,
        "an unrelated credential keeps its weight"
    );
}

#[test]
fn serial_merge_spares_the_endorsed_victim_and_caps_the_attackers() {
    let key = SerialHmacKey::new([7u8; 32]);
    let hmac = RawSerial::new(b"SN-VICTIM-01")
        .expect("ASCII serial")
        .hmac(&key, "MAKE", "MODEL");
    let victim = 1u128;
    let attackers = [2u128, 3];
    let links: Vec<SerialLink> = std::iter::once(victim)
        .chain(attackers)
        .map(|id| SerialLink {
            credential: credential(id),
            hmac,
        })
        .collect();
    let credentials: Vec<CredentialId> = (1..=29u128).map(credential).collect();
    let resolved = resolve_effective_contributors(credentials, &links);
    let mut params = fixture_params();
    params.diminishing_scale = 0.0;

    let mut images = vec![
        ImageBuilder::new("victim", victim)
            .standing(Standing::Endorsed)
            .evidence(0.75)
            .capture(vec![b'a', b'a'])
            .build(),
    ];
    for (slot, attacker) in attackers.iter().enumerate() {
        for index in 0..2u8 {
            images.push(
                ImageBuilder::new(&format!("attack-{attacker}-{index}"), *attacker)
                    .standing(Standing::New)
                    .capture(vec![b'z', b'a' + slot as u8, b'a' + index])
                    .build(),
            );
        }
    }
    for index in 0..20u128 {
        images.push(
            ImageBuilder::new(&format!("trusted-{index}"), 10 + index)
                .standing(Standing::Endorsed)
                .capture(vec![b'o', index as u8])
                .build(),
        );
    }

    let before = weight_look(
        &params,
        &look_input_with(images.clone(), &[(region(), 0.0)]),
    );
    let mut merged = images;
    for image in &mut merged {
        image.contributor = resolved[&image.credential];
    }
    let after = weight_look(&params, &look_input_with(merged, &[(region(), 0.0)]));

    let victim_before = weight(&before, "victim");
    let victim_after = weight(&after, "victim");
    let victim_raw = before
        .images
        .iter()
        .find(|image| image.id.as_str() == "victim")
        .expect("victim is in the report")
        .raw;
    assert!((victim_before - victim_raw).abs() < 1e-12);
    assert!((victim_after - victim_before).abs() < 1e-12);
    assert!(
        !after.caps.reductions.iter().any(|reduction| reduction
            .image
            .as_ref()
            .is_some_and(|id| id.as_str() == "victim")),
        "the victim was capped"
    );
    for image in after
        .images
        .iter()
        .filter(|image| image.id.as_str().starts_with("trusted-"))
    {
        assert!(
            (image.total - image.raw).abs() < 1e-12,
            "{} was reduced",
            image.id
        );
    }
    for attacker in attackers {
        let before_total: f64 = (0..2)
            .map(|index| weight(&before, format!("attack-{attacker}-{index}")))
            .sum();
        let after_total: f64 = (0..2)
            .map(|index| weight(&after, format!("attack-{attacker}-{index}")))
            .sum();
        assert!(after_total <= before_total + 1e-9);
    }
    assert!(after.caps.reductions.iter().any(|reduction| {
        reduction.reason == CapReason::ContributorCap
            && reduction
                .image
                .as_ref()
                .is_some_and(|id| id.as_str().starts_with("attack-"))
    }));
}

#[test]
fn capture_tuple_distinguishes_every_field() {
    let base = SanitizedMetadata {
        make: None,
        model: None,
        firmware: None,
        lens_model: None,
        focal_length: None,
        iso: None,
        shutter: None,
        aperture: None,
        exposure_compensation: None,
        as_shot_wb: None,
        capture_month: None,
        software: None,
        render_tag: None,
        render_tag_malformed: false,
        look: None,
    };
    let mut with_focal = base.clone();
    with_focal.focal_length = FocalLength::new(50.0);
    let mut with_shutter = base.clone();
    with_shutter.shutter = ExposureTime::new(50.0);

    let focal = CaptureTuple::from_metadata(&with_focal).expect("encodes");
    let shutter = CaptureTuple::from_metadata(&with_shutter).expect("encodes");
    let empty = CaptureTuple::from_metadata(&base).expect("encodes");
    assert_ne!(focal, shutter);
    assert_ne!(focal, empty);
    assert_ne!(shutter, empty);
}
