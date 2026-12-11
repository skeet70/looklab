// SPDX-License-Identifier: AGPL-3.0-or-later
//! Regression for answer-conditioned exposure corrections in controls assessment.
//! Synthetic samples test the scoring procedure; no camera evidence is published.

use super::*;
use crate::assessment::{P22_OBSERVED_MEDIAN_DE, PinnedModes};
use crate::pool::PhysicalContext;
use looklab_color::{Mat3, Rgb, Xyz};
use looklab_model::realization::Settings;
use looklab_model::{Look, realization::*};
use looklab_samples::*;
use looklab_schema::*;

const SPACE: looklab_fit::RgbSpace = looklab_fit::RgbSpace::Srgb;
const CLIP: f64 = 1.0;

fn transform() -> Mat3 {
    let r = SPACE.rgb_linear_to_xyz(Rgb::from_array([1., 0., 0.]));
    let g = SPACE.rgb_linear_to_xyz(Rgb::from_array([0., 1., 0.]));
    let b = SPACE.rgb_linear_to_xyz(Rgb::from_array([0., 0., 1.]));
    Mat3([[r.x, g.x, b.x], [r.y, g.y, b.y], [r.z, g.z, b.z]])
}

fn crm(dr200: f64, dr400: f64) -> ControlResponseModel {
    let modes = [("dr100", 0.), ("dr200", dr200), ("dr400", dr400)]
        .into_iter()
        .map(|(mode, ev)| ModeOffset {
            control: ControlKey::new("dynamic_range").unwrap(),
            value: ControlValue::Enum(EnumValue::new(mode).unwrap()),
            ev,
        })
        .collect();
    ControlResponseModel {
        body: BodyId::new("test/body").unwrap(),
        epoch: 1,
        base_sim: SimKey::new("sim").unwrap(),
        version: 1,
        controls: vec![],
        interactions: vec![],
        wb: WbEffect::default(),
        exposure: ExposureEffect {
            modes,
            steps: vec![],
        },
        support: Support::default(),
    }
}

fn model(crm: ControlResponseModel) -> ExactModel {
    let target = FamilyTargetId {
        family: LookId::new("sim").unwrap(),
        version: TargetVersion::new(1).unwrap(),
    };
    ExactModel::new(
        Look::colorimetric(),
        Some(crm.clone()),
        MatchParams {
            format: MatchParamsFormat::V1,
            stage: MatchStage::Native,
            body: crm.body.clone(),
            transform: MatchTransform {
                version: 1,
                camera_to_xyz: transform().0,
                delta: [0.; 6],
            },
            exposure: vec![],
            wb: vec![],
        },
        MatchRealizationParams {
            format: MatchParamsFormat::V1,
            realization: BodyRealizationVersionId {
                realization: BodyRealizationId {
                    body: crm.body,
                    epoch: ControlEpochId::new(1),
                    native_sim: crm.base_sim,
                },
                version: RealizationVersion::new(1).unwrap(),
                target: target.clone(),
            },
            family: target,
            version: 1,
            control_response_version: 1,
            clip_k: CLIP,
            firmware: vec![FirmwareOffset {
                firmware: FirmwareId::parse("test/body@1:1.00").unwrap(),
                t_shift: 0.0,
                log_g_shift: 0.0,
                state: None,
            }],
            firmware_not_estimated: Vec::new(),
            firmware_binding: None,
        },
        CLIP,
        SPACE,
        1,
        1,
    )
    .unwrap()
}

fn settings(mode: &str) -> Settings {
    Settings::new().with(
        ControlKey::new("dynamic_range").unwrap(),
        ControlValue::Enum(EnumValue::new(mode).unwrap()),
    )
}

// Truth is frozen independently of the candidate, with capture-to-capture scatter.
fn samples(
    truth: &ControlResponseModel,
    settings: &Settings,
    scatter: Nuisance,
    capture: usize,
) -> SampleSet {
    let realization = realize(
        &Look::colorimetric(),
        Some(truth),
        settings,
        ExposureInput::CapturedRaw,
    )
    .unwrap();
    let mut inputs = vec![];
    let mut outputs = vec![];
    let colours = [
        [1., 1., 1.],
        [1., 0.45, 0.4],
        [0.5, 1., 0.45],
        [0.4, 0.55, 1.],
        [1., 0.85, 0.4],
        [0.45, 1., 0.9],
        [1., 0.48, 0.85],
        [0.75, 0.85, 1.],
    ];
    for lightness in [0.16, 0.28, 0.42, 0.56] {
        for colour in colours {
            let rgb = colour.map(|x| (x * lightness * 0.4 * (1. + 0.008 * capture as f64)) as f32);
            let corrected = scatter.camera_correction().apply(rgb.map(f64::from));
            let scene = Xyz::from_array(transform().mul_vec(core::array::from_fn(|i| {
                corrected[i] * realization.wb_gain[i] * libm::exp2(realization.exposure_ev)
            })));
            let ucs = looklab_fit::post_clip(&realization.look, scene, SPACE, CLIP);
            let jmh = looklab_color::ucs::ucs_to_jmh(ucs, looklab_color::ucs::UcsSpace::Ucs);
            let xyz = looklab_model::solve::reference_model().jmh_to_xyz(jmh);
            let output = SPACE.xyz_to_rgb_linear(xyz);
            inputs.push(rgb);
            outputs.push([output.r as f32, output.g as f32, output.b as f32]);
        }
    }
    let n = inputs.len();
    SampleSet::new(
        SampleHeader {
            n: n as u32,
            input_space: InputSpace::CameraRgbWbLinear,
            output_space: OutputSpace::Srgb,
            wb_multipliers: [1.; 3],
            cct_hint_k: 0.,
            exposure_hint_ev: 0.,
            rerender_group: None,
            prep_version: PrepVersion::new(1),
            prior_transform_version: PriorTransformVersion::new(1),
            prep_params_hash: PrepParamsHash::new([0; 32]),
        },
        inputs,
        outputs,
        vec![1.; n],
        vec![SampleFlags::NONE; n],
    )
    .unwrap()
}

#[test]
fn unaided_controls_reject_wrong_exposure_curves_that_scored_jpeg_conditioning_hid() {
    let schema = validate_control_schema("body: test/body\nepochs:\n  - id: 1\n    firmware: { from: '1.00', to: '1.99' }\n    native_sims:\n      - key: sim\n        look: sim\n        makernote: { tag: FilmMode, value: 0x0000 }\n    exposure_modes:\n      - key: dr100\n      - key: dr200\n      - key: dr400\n    controls:\n      - key: dynamic_range\n        type: enum\n        values: [dr100, dr200, dr400]\n        default: dr100\n        look_affecting: true\n        affects: [exposure]\n    solve_plan: []\n").unwrap();
    let epoch = &schema.epochs[0];
    let defaults = default_settings(epoch);
    let truth = crm(1., 1.5);
    let cases = [
        ("dr200", -0.04, -0.012, 0.007),
        ("dr400", 0.05, 0.009, -0.015),
        ("dr200", 0.03, 0.014, -0.009),
        ("dr400", -0.06, -0.010, 0.015),
        ("dr200", 0.07, -0.005, 0.012),
        ("dr400", -0.05, 0.008, -0.010),
    ];
    let captures: Vec<_> = cases
        .into_iter()
        .enumerate()
        .map(|(i, (mode, exposure, wb_r, wb_b))| {
            let actual = settings(mode);
            let target = samples(
                &truth,
                &actual,
                Nuisance {
                    exposure,
                    wb_r,
                    wb_b,
                },
                i,
            );
            let image = evidence::EvidenceImage {
                pool_index: i,
                group: crate::assessment::EvidenceGroup::new(format!("capture-{i}")).unwrap(),
                context: PhysicalContext {
                    firmware: FirmwareId::parse("test/body@1:1.00").unwrap(),
                    wb_mode: WbModeKey::new("Custom").unwrap(),
                },
                combination: crate::assessment::setting_combination(&actual, epoch),
                settings: actual,
            };
            (image, target)
        })
        .collect();

    // These predeclared 0.25–0.4 EV errors were nearly erased when the
    // old protocol fitted nuisance to the scored JPEG under the true setting.
    for (dr200, dr400, honest) in [(1., 1.5, true), (0.6, 1.2, false), (1.4, 1.75, false)] {
        let candidate = model(crm(dr200, dr400));
        let mut observations = vec![];
        let mut recoveries = vec![];
        let mut claims = BTreeMap::new();
        for (image, target) in &captures {
            let probe: Vec<_> = (0..target.n()).collect();
            recoveries.push(
                score_capture(
                    &candidate,
                    &schema,
                    epoch,
                    image,
                    transform(),
                    target,
                    &probe,
                    Some(&defaults),
                    &mut observations,
                )
                .unwrap()
                .unwrap(),
            );
            collect_claims(epoch, image, &mut claims);
        }
        let context = &captures[0].0.context;
        let realization = BodyRealizationId {
            body: context.firmware.body.clone(),
            epoch: ControlEpochId::new(1),
            native_sim: SimKey::new("sim").unwrap(),
        };
        let mut points: Vec<_> = captures.iter().map(|(image, _)| image.point()).collect();
        points.sort();
        points.dedup();
        let cells: BTreeSet<_> = observations.iter().map(|row| row.cell.clone()).collect();
        // These in-memory observed-row stand-ins exercise the actual report
        // reducer as well as capture scoring. They are never stored or used
        // as camera evidence; the separate synthetic-source guard still holds.
        let assessment = assess_controls(ControlsAssessmentInput {
            binding: AssessmentBinding {
                subject: ModelSubject::BodyRealization {
                    realization: realization.clone(),
                },
                candidate: ModelVersionId::BodyRealization {
                    realization: BodyRealizationVersionId {
                        realization: realization.clone(),
                        version: RealizationVersion::new(1).unwrap(),
                        target: FamilyTargetId {
                            family: LookId::new("sim").unwrap(),
                            version: TargetVersion::new(1).unwrap(),
                        },
                    },
                },
                scope: ReportScope {
                    points,
                    combination_basis: CombinationBasis::Enumerated,
                    defaults_assessed: false,
                    output_encoding: OutputEncoding::Srgb,
                    colour_cells: cells.into_iter().collect(),
                    exposure_cells: vec![],
                    assessed_bodies: vec![realization.body.clone()],
                    assessed_domain: DomainId::new("supported-probes").unwrap(),
                },
                provenance: ReportProvenance {
                    rule_revision: RuleRevision::new(CONTROLS_MATCHING_UNAIDED_RULE).unwrap(),
                    fitter: SourceRef::new("looklab-fit@test").unwrap(),
                    evaluator: SourceRef::new("looklab-worker@test").unwrap(),
                    model: SourceRef::new("looklab-model@test").unwrap(),
                    probe_set: ProbeSetId::new("v1").unwrap(),
                    effective_options: Sha256Hex::from_bytes([0; 32]),
                    partition_policy: Sha256Hex::from_bytes([1; 32]),
                    assessment_seeds: vec![],
                },
                dependencies: vec![DependencyRef::required(
                    DependencyKind::Transform,
                    DependencyTarget::transform(&realization.body, 1),
                )],
            },
            schema: schema.clone(),
            epoch: 1,
            pinned: PinnedModes {
                firmware: vec![context.firmware.clone()],
                wb_modes: vec![context.wb_mode.clone()],
            },
            training: vec![SettingObservation {
                group: crate::assessment::EvidenceGroup::new("training-default").unwrap(),
                settings: defaults.clone(),
                firmware: Some(context.firmware.clone()),
                wb_mode: Some(context.wb_mode.clone()),
                source: EvidenceSource::Observed,
            }],
            held_out: observations,
            recoveries,
            claims: claims.into_values().collect(),
        });
        let report = &assessment.report;
        report.validate(&assessment.dependencies).unwrap();
        let error = report.metrics.get(MetricKey::MedianDePostClip).unwrap();
        assert_eq!(
            error <= P22_OBSERVED_MEDIAN_DE,
            honest,
            "absolute median ΔE {error}"
        );
        assert_eq!(
            report.metrics.get(MetricKey::RecoveryRate),
            Some(if honest { 1.0 } else { 0.5 })
        );
        assert_eq!(
            report.outcome,
            if honest {
                AssessmentOutcome::Pass
            } else {
                AssessmentOutcome::Fail
            }
        );
    }
}
