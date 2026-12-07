// SPDX-License-Identifier: AGPL-3.0-or-later
#![cfg(feature = "synth")]

use looklab_fit::synth::{MultiBodyConfig, multi_body};
use looklab_fit::{
    BodyWarmStart, ExposureOffset, FitError, FitOptions, HierOptions, HierStateGeneration,
    NativeEndpoint, NativeEndpointFamilyClip, NativeEndpointResidualMask, certify_native_endpoint,
    fit_hierarchical,
};
use looklab_model::clip::ClipSettings;

#[test]
fn a_shared_component_endpoint_certifies_without_probe_covariance() {
    use looklab_fit::hierarchical::ProbeCovarianceAbsence;

    let input = multi_body(&MultiBodyConfig {
        seed: 0x51e2_0018,
        bodies: 3,
        images_per_body: 2,
        samples_per_image: 16,
        look_families: 2,
        exposure_modes: 1,
        wb_modes: 1,
        ..MultiBodyConfig::default()
    })
    .body_data();
    let options = HierOptions {
        fit: FitOptions {
            max_samples_per_image: 16,
            hessian_samples: 32,
            max_sweeps: 1,
            sweep_budget: 128.0,
            ..FitOptions::default()
        },
        outer_iterations: 1,
        body_iterations: 1,
        ..HierOptions::default()
    };
    let saved = fit_hierarchical(&input, &options).expect("saved fit");
    assert_eq!(saved.families.len(), 2);
    assert_eq!(saved.components.len(), 1);
    let endpoint = NativeEndpoint {
        state: saved.state.clone(),
        family_clips: saved
            .families
            .iter()
            .map(|family| NativeEndpointFamilyClip {
                target: family.target.clone(),
                clip: ClipSettings {
                    k: family.clip_k,
                    ..ClipSettings::default_v1()
                },
            })
            .collect(),
        residual_masks: Vec::new(),
    };
    let result =
        certify_native_endpoint(&input, &options, &endpoint).expect("component certification");
    assert!(result.diagnostics.family_certificate.is_some());
    assert_eq!(result.families.len(), 2);
    for family in &result.families {
        assert_eq!(
            family.probe_covariance_absence,
            Some(ProbeCovarianceAbsence::HistoricalCertification)
        );
        assert!(family.probes.probes.is_empty());
        assert_eq!(family.probes.supported_fraction, 0.0);
    }
}

#[test]
fn native_endpoint_preserves_rendering_and_rejects_unbound_or_incomplete_states() {
    let data = multi_body(&MultiBodyConfig {
        seed: 0x51e2_0017,
        bodies: 2,
        images_per_body: 1,
        samples_per_image: 16,
        look_families: 1,
        exposure_modes: 1,
        wb_modes: 1,
        ..MultiBodyConfig::default()
    });
    let mut input = data.body_data();
    for body in &mut input.bodies {
        body.warm = Some(BodyWarmStart {
            delta: body.transform.delta(),
            exposure: vec![ExposureOffset {
                mode: body.default_mode,
                offset: 0.0,
            }],
            wb: vec![(body.default_wb_mode, [0.0; 2])],
        });
    }
    let options = HierOptions {
        fit: FitOptions {
            seed: 11,
            max_samples_per_image: 16,
            hessian_samples: 32,
            max_sweeps: 1,
            sweep_budget: 128.0,
            exposure_prior_sd: 0.04,
            exposure_mode_prior_sd: 0.2,
            capture_wb_prior_sd: looklab_fit::CaptureWbPriorSd(0.008),
            body_wb_prior_sd: looklab_fit::BodyWbPriorSd(0.008),
            ..FitOptions::default()
        },
        outer_iterations: 1,
        body_iterations: 1,
        ..HierOptions::default()
    };
    let original = fit_hierarchical(&input, &options).expect("saved fit");
    let endpoint = NativeEndpoint {
        state: original.state.clone(),
        family_clips: original
            .families
            .iter()
            .map(|family| NativeEndpointFamilyClip {
                target: family.target.clone(),
                clip: ClipSettings {
                    k: family.clip_k,
                    ..ClipSettings::default_v1()
                },
            })
            .collect(),
        residual_masks: Vec::new(),
    };
    let certified =
        certify_native_endpoint(&input, &options, &endpoint).expect("fixed-state certification");
    assert_eq!(certified.state.generation, HierStateGeneration::CURRENT);
    assert_eq!(certified.families.len(), original.families.len());
    for (before, after) in original.families.iter().zip(&certified.families) {
        assert_eq!(
            before
                .look
                .coef_vector()
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>(),
            after
                .look
                .coef_vector()
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            after.probe_covariance_absence,
            Some(looklab_fit::hierarchical::ProbeCovarianceAbsence::HistoricalCertification)
        );
        assert!(after.probes.probes.is_empty());
        assert_eq!(after.clip_k, before.clip_k);
    }
    assert_eq!(certified.state.bodies, endpoint.state.bodies);
    assert_eq!(certified.state.realizations, endpoint.state.realizations);
    let mut changed_input = input.clone();
    changed_input.bodies[0].realizations[0].images[0]
        .image
        .trust_weight *= 0.5;
    assert!(matches!(
        certify_native_endpoint(&changed_input, &options, &endpoint),
        Err(FitError::ResumeMismatch)
    ));
    let mut invalid = endpoint.clone();
    let gauge = &original.components[0];
    let designated = invalid
        .state
        .bodies
        .iter_mut()
        .find(|body| body.id.as_str() == gauge.designated.as_str())
        .expect("designated body");
    designated
        .state
        .exposure
        .iter_mut()
        .find(|offset| offset.mode == gauge.exposure_mode)
        .expect("observed gauge mode")
        .offset = 0.25;
    assert!(matches!(
        certify_native_endpoint(&input, &options, &invalid),
        Err(FitError::ResumeMismatch)
    ));
    invalid = endpoint.clone();
    let designated = invalid
        .state
        .bodies
        .iter_mut()
        .find(|body| body.id.as_str() == gauge.designated.as_str())
        .expect("designated body");
    designated
        .state
        .wb
        .iter_mut()
        .find(|(mode, _)| *mode == gauge.wb_mode)
        .expect("observed gauge WB")
        .1 = [0.01, 0.0];
    assert!(matches!(
        certify_native_endpoint(&input, &options, &invalid),
        Err(FitError::ResumeMismatch)
    ));
    invalid = endpoint.clone();
    invalid.state.bodies[0].state.exposure.clear();
    assert!(matches!(
        certify_native_endpoint(&input, &options, &invalid),
        Err(FitError::ResumeMismatch)
    ));
    invalid = endpoint.clone();
    invalid.state.bodies[0].state.wb.clear();
    assert!(matches!(
        certify_native_endpoint(&input, &options, &invalid),
        Err(FitError::ResumeMismatch)
    ));
    invalid = endpoint.clone();
    invalid
        .state
        .firmware
        .pop()
        .expect("referenced firmware state");
    assert!(matches!(
        certify_native_endpoint(&input, &options, &invalid),
        Err(FitError::ResumeMismatch)
    ));
    invalid = endpoint.clone();
    invalid.state.generation = HierStateGeneration(5);
    assert!(matches!(
        certify_native_endpoint(&input, &options, &invalid),
        Err(FitError::ResumeMismatch)
    ));
    let resume_options = HierOptions {
        resume: Some(invalid.state.clone()),
        ..options.clone()
    };
    assert!(matches!(
        fit_hierarchical(&input, &resume_options),
        Err(FitError::ResumeMismatch)
    ));
    invalid = endpoint.clone();
    invalid.state.realizations[0].state.nuisances.clear();
    assert!(matches!(
        certify_native_endpoint(&input, &options, &invalid),
        Err(FitError::ResumeMismatch)
    ));
    invalid = endpoint.clone();
    invalid.family_clips.push(invalid.family_clips[0].clone());
    assert!(matches!(
        certify_native_endpoint(&input, &options, &invalid),
        Err(FitError::ResumeMismatch)
    ));
    invalid = endpoint.clone();
    let mut wrong_lambdas = invalid.state.families[0].lambdas;
    wrong_lambdas.tone += 1.0;
    invalid.residual_masks.push(NativeEndpointResidualMask {
        target: invalid.state.families[0].target.clone(),
        lambdas: wrong_lambdas,
        residual_free: vec![false; looklab_model::basis::RESIDUAL_COEFS],
    });
    assert!(matches!(
        certify_native_endpoint(&input, &options, &invalid),
        Err(FitError::ResumeMismatch)
    ));
    invalid = endpoint.clone();
    invalid.residual_masks.push(NativeEndpointResidualMask {
        target: invalid.state.families[0].target.clone(),
        lambdas: invalid.state.families[0].lambdas,
        residual_free: vec![false; looklab_model::basis::RESIDUAL_COEFS - 1],
    });
    assert!(matches!(
        certify_native_endpoint(&input, &options, &invalid),
        Err(FitError::ResumeMismatch)
    ));
    invalid = endpoint.clone();
    invalid.state.families[0].theta[0] = f64::NAN;
    assert!(matches!(
        certify_native_endpoint(&input, &options, &invalid),
        Err(FitError::ResumeMismatch)
    ));
    invalid = endpoint.clone();
    invalid.state.converged = true;
    invalid.state.families_certified = true;
    invalid.state.realizations[0].state.nuisances[0].exposure += 4.0;
    match certify_native_endpoint(&input, &options, &invalid) {
        Ok(fit) => {
            assert!(!fit.diagnostics.converged);
            assert!(!fit.state.converged);
            assert_eq!(
                fit.state.realizations[0].state.nuisances[0]
                    .exposure
                    .to_bits(),
                invalid.state.realizations[0].state.nuisances[0]
                    .exposure
                    .to_bits(),
            );
        }
        Err(FitError::Hierarchy(_)) | Err(FitError::RowContext(_)) => {}
        Err(error) => panic!("unexpected endpoint error: {error:?}"),
    }
    invalid = endpoint;
    invalid.state.sigma[0].1 = 0.0;
    assert!(matches!(
        certify_native_endpoint(&input, &options, &invalid),
        Err(FitError::ResumeMismatch)
    ));
}
