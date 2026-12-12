// SPDX-License-Identifier: AGPL-3.0-or-later
//! Look file round-trip: bit-identical coefficients and byte-identical re-encode.

use looklab_model::basis::{TONE_COEFS, TONE_KNOTS};
use looklab_model::file::identity;
use looklab_model::look::{ColorLayer, Look, Residual, ResidualBasis, Tint};
use looklab_model::{ClipSettings, LookDocument, Tone};

fn decorated() -> Look {
    let mut beta = [0.0_f64; TONE_COEFS];
    beta[2] = 0.05;
    beta[13] = 0.3;
    let tone = Tone::spline(0.25, beta).expect("non-negative betas");
    let tint = Tint {
        a: (0..12).map(|index| 0.1 * index as f64 - 0.5).collect(),
        b: (0..12).map(|index| -0.07 * index as f64 + 0.3).collect(),
    };
    let mut color = ColorLayer::zeros();
    for component in [&mut color.g, &mut color.r, &mut color.lambda] {
        for (index, coefficient) in component
            .plane
            .iter_mut()
            .chain(component.volume.iter_mut())
            .chain(component.core.iter_mut())
            .enumerate()
        {
            *coefficient = libm::sin(index as f64 * 0.001);
        }
    }
    let residual = Residual {
        values: (0..looklab_model::basis::RESIDUAL_COEFS)
            .map(|index| libm::sin(index as f64 * 0.01))
            .collect(),
        basis: ResidualBasis::Grid,
    };
    Look::new(tone, tint, color, residual, ClipSettings::default_v1()).expect("valid look")
}

#[test]
fn round_trip_is_exact_for_spline_looks() {
    let look = decorated();
    let document = LookDocument::from_look(identity("round-trip", "1.0.0").unwrap(), look.clone())
        .expect("document");
    let bytes = document.encode().expect("encode");
    let decoded = LookDocument::decode(&bytes).expect("decode");
    assert_eq!(decoded.layers, Some(look));
    assert_eq!(decoded.file, document.file);
    assert_eq!(decoded.encode().expect("re-encode"), bytes);
}

#[test]
fn fitted_regularization_round_trips_without_changing_rendered_probes() {
    use looklab_model::file::{Regularization, RegularizationStatus};

    let document = LookDocument::from_look(
        identity("smoothing", "1.0.0").unwrap(),
        Look::colorimetric(),
    )
    .expect("reference document");
    for regularization in [
        Regularization::recorded(0.0, 0.125, 3.75, 8.0),
        Regularization::recorded(0.0, 0.0, 0.0, 0.0),
    ] {
        let mut fitted = document.clone();
        fitted.file.regularization = regularization;
        let bytes = fitted.encode().expect("encode fitted");
        let decoded = LookDocument::decode(&bytes).expect("decode fitted");
        assert_eq!(decoded.file.regularization, regularization);
        assert_eq!(
            decoded.file.regularization_status(),
            Some(RegularizationStatus::Recorded)
        );
        assert_eq!(decoded.encode().expect("re-encode fitted"), bytes);
        let expected = document.target().expect("reference target");
        let actual = decoded.target().expect("decoded target");
        for probe in looklab_model::probes::v1().probes {
            match (expected.encoded(probe.xyz), actual.encoded(probe.xyz)) {
                (Ok(left), Ok(right)) => {
                    assert_eq!(left.r.to_bits(), right.r.to_bits());
                    assert_eq!(left.g.to_bits(), right.g.to_bits());
                    assert_eq!(left.b.to_bits(), right.b.to_bits());
                }
                (left, right) => assert_eq!(left, right),
            }
        }
    }
}

#[test]
fn historical_regularization_is_not_inferred_from_zero_weights() {
    use looklab_model::file::RegularizationStatus;

    let mut legacy = LookDocument::from_look(
        identity("legacy-smoothing", "1.0.0").unwrap(),
        Look::colorimetric(),
    )
    .expect("legacy document");
    legacy.file.provenance.software = "looklab-worker 0.1.0".to_string();
    let bytes = legacy.encode().expect("historical wire");
    let decoded = LookDocument::decode(&bytes).expect("decode historical");
    assert_eq!(
        decoded.file.regularization_status(),
        Some(RegularizationStatus::Unrecorded)
    );
    assert_eq!(decoded.file.regularization.status, None);
    assert_eq!(decoded.encode().expect("preserve historical wire"), bytes);
    legacy.file.provenance.software = "independent-author".to_string();
    let decoded = LookDocument::decode(&legacy.encode().expect("encode imported")).expect("decode");
    assert_eq!(decoded.file.regularization_status(), None);
}

#[test]
fn recorded_regularization_rejects_invalid_strengths() {
    use looklab_model::file::{Regularization, RegularizationStatus};

    let mut document = LookDocument::from_look(
        identity("bad-smoothing", "1.0.0").unwrap(),
        Look::colorimetric(),
    )
    .expect("document");
    for bad in [-0.01, f64::INFINITY, f64::NAN] {
        document.file.regularization = Regularization::recorded(0.0, bad, 1.0, 2.0);
        assert!(document.encode().is_err());
    }
    document.file.regularization = Regularization::recorded(1.0, 0.0, 0.0, 0.0);
    document.file.regularization.status = Some(RegularizationStatus::NotApplicable);
    assert!(document.encode().is_err());
}

#[test]
fn round_trip_is_exact_for_colorimetric_looks() {
    let look = Look::colorimetric();
    let document = LookDocument::from_look(identity("identity", "0.1.0").unwrap(), look.clone())
        .expect("document");
    let bytes = document.encode().expect("encode");
    let decoded = LookDocument::decode(&bytes).expect("decode");
    assert_eq!(decoded.layers, Some(look));
    assert_eq!(decoded.encode().expect("re-encode"), bytes);
}

#[test]
fn coefficients_survive_bit_for_bit() {
    let look = decorated();
    let document = LookDocument::from_look(identity("bits", "2.0.0").unwrap(), look.clone())
        .expect("document");
    let decoded = LookDocument::decode(&document.encode().expect("encode")).expect("decode");
    let original = look.coef_vector();
    let recovered = decoded.layers.expect("layers").coef_vector();
    assert_eq!(original.len(), recovered.len());
    for (a, b) in original.iter().zip(recovered.iter()) {
        assert_eq!(a.to_bits(), b.to_bits());
    }
}

#[test]
fn documented_viewing_condition_names_decode() {
    let json = r#"{"white":"D65","L_A":4.074366543152521,"Y_b":20.0,"surround":"average","discount_illuminant":true}"#;
    let record: looklab_model::file::ViewingConditionsRecord =
        serde_json::from_str(json).expect("documented names");
    assert!((record.l_a - 4.074_366_543_152_521).abs() < 1e-15);
    assert_eq!(record.y_b, 20.0);
    let encoded = serde_json::to_string(&record).expect("serialize");
    assert!(encoded.contains("\"L_A\""));
    assert!(encoded.contains("\"Y_b\""));
}

#[test]
fn non_finite_coefficients_are_rejected() {
    let mut look = decorated();
    look.residual.values[0] = f64::NAN;
    assert!(look.validate().is_err());
    assert!(LookDocument::from_look(identity("nan", "1.0.0").unwrap(), look.clone()).is_err());

    let mut look = decorated();
    let layout = look.layout();
    let mut coef = look.coef_vector();
    coef[layout.tint_a.start] = f64::INFINITY;
    assert!(look.apply_coef(&coef).is_err());
}

#[test]
fn canonical_coefficient_refs_are_enforced() {
    let look = decorated();
    let mut file = looklab_model::LookFile::from_look(identity("refs", "1.0.0").unwrap(), &look)
        .expect("file");
    file.layers.as_mut().expect("layers").hue.coef_ref =
        looklab_model::BinRef::new("bin:G").unwrap();
    assert!(LookDocument::new(file, look.clone()).is_err());

    let colorimetric = Look::colorimetric();
    let mut file =
        looklab_model::LookFile::from_look(identity("refs2", "1.0.0").unwrap(), &colorimetric)
            .expect("file");
    file.layers.as_mut().expect("layers").tone.coef_ref =
        Some(looklab_model::BinRef::new("bin:T").unwrap());
    assert!(LookDocument::new(file, colorimetric).is_err());
}

#[test]
fn uncertainty_arrays_round_trip() {
    use looklab_model::{Density, ProbeCovariance, ProbeScalars, UncertaintyData, probes};

    let probes = probes::V1_PROBE_COUNT;
    let covariance = ProbeCovariance::new(probes, vec![0.25; probes * 9]).expect("covariance");
    let post = ProbeCovariance::new(probes, vec![0.1; probes * 9]).expect("post covariance");
    let bias = ProbeScalars::new(vec![0.2; probes]).expect("bias");
    let sigma = ProbeScalars::new(vec![0.3; probes]).expect("sigma");
    let sigma_post = ProbeScalars::new(vec![0.1; probes]).expect("post sigma");
    let reliable = ProbeScalars::new(vec![1.0; probes]).expect("reliable");
    let support = ProbeScalars::new(vec![1.0; probes]).expect("support");
    let density = Density::new(vec![1.5; probes]).expect("density");
    use looklab_model::file::PostCovarianceState;
    let mut states = vec![PostCovarianceState::Estimated; probes];
    states[0] = PostCovarianceState::PartlyClipped;
    let mut sampling = vec![looklab_model::file::ProbeSamplingCovariance::default(); probes];
    sampling[2].post[0][0] = 0.125;
    let mut moment = vec![0.0; probes * 9];
    moment[2 * 9 + 4] = 0.5;
    let model_error = ProbeCovariance::new(probes, moment.clone()).expect("moment");
    moment[2 * 9 + 4] = 0.375;
    let model_error_post = ProbeCovariance::new(probes, moment).expect("post moment");
    let document = LookDocument::from_look(identity("unc", "1.0.0").unwrap(), decorated())
        .expect("document")
        .with_uncertainty(UncertaintyData {
            probe_cov: Some(covariance.clone()),
            probe_cov_post: Some(post.clone()),
            post_covariance_states: states.clone(),
            probe_sampling_covariance: sampling.clone(),
            probe_model_error: Some(model_error.clone()),
            probe_model_error_post: Some(model_error_post.clone()),
            fit_covariance: Default::default(),
            band_factor: looklab_model::file::BandFactor::new(1.25).unwrap(),
            probe_bias: Some(bias.clone()),
            probe_sigma: Some(sigma.clone()),
            probe_sigma_post: Some(sigma_post.clone()),
            probe_pre_reliable: Some(reliable.clone()),
            support: Some(support.clone()),
            density: Some(density.clone()),
        })
        .expect("uncertainty");
    let bytes = document.encode().expect("encode");
    let decoded = LookDocument::decode(&bytes).expect("decode");
    assert_eq!(decoded.uncertainty.probe_cov, Some(covariance));
    assert_eq!(decoded.uncertainty.probe_cov_post, Some(post));
    assert_eq!(decoded.uncertainty.post_covariance_states, states);
    assert_eq!(decoded.uncertainty.probe_sampling_covariance, sampling);
    assert_eq!(decoded.uncertainty.probe_model_error, Some(model_error));
    assert_eq!(
        decoded.uncertainty.probe_model_error_post,
        Some(model_error_post)
    );
    let restricted = decoded.uncertainty.restrict_to(&[2, 0]).unwrap();
    assert_eq!(
        restricted
            .probe_model_error_post
            .map(|moment| moment.values),
        Some(
            [
                vec![0.0, 0.0, 0.0, 0.0, 0.375, 0.0, 0.0, 0.0, 0.0],
                vec![0.0; 9]
            ]
            .concat()
        )
    );
    assert_eq!(
        decoded
            .uncertainty
            .restrict_to(&[2, 0])
            .unwrap()
            .probe_sampling_covariance,
        vec![sampling[2], sampling[0]]
    );
    assert_eq!(
        decoded
            .uncertainty
            .restrict_to(&[2, 0])
            .unwrap()
            .post_covariance_states,
        vec![
            PostCovarianceState::Estimated,
            PostCovarianceState::PartlyClipped
        ]
    );
    assert_eq!(decoded.uncertainty.probe_bias, Some(bias));
    assert_eq!(decoded.uncertainty.probe_sigma, Some(sigma));
    assert_eq!(decoded.uncertainty.probe_sigma_post, Some(sigma_post));
    assert_eq!(decoded.uncertainty.probe_pre_reliable, Some(reliable));
    assert_eq!(decoded.uncertainty.support, Some(support));
    assert_eq!(decoded.uncertainty.density, Some(density));
    assert_eq!(decoded.encode().expect("re-encode"), bytes);
}

#[test]
fn exposure_reference_fields_round_trip_and_legacy_defaults_are_unknown() {
    use looklab_model::file::{ExposureOriginSd, ExposureOriginSetId, UncertaintyRecord};
    let legacy: UncertaintyRecord = serde_json::from_str(r#"{"method":"sandwich"}"#).unwrap();
    assert_eq!(legacy.exposure_origin_sd, None);
    assert_eq!(legacy.exposure_origin_set, None);

    let mut document = LookDocument::from_look(
        identity("exposure-reference", "1.0.0").unwrap(),
        Look::colorimetric(),
    )
    .unwrap();
    let sd = ExposureOriginSd::checked(0.125);
    let set = Some(ExposureOriginSetId::from_digest([42; 32]));
    document.file.uncertainty.exposure_origin_sd = sd;
    document.file.uncertainty.exposure_origin_set = set;
    let decoded = LookDocument::decode(&document.encode().unwrap()).unwrap();
    assert_eq!(decoded.file.uncertainty.exposure_origin_sd, sd);
    assert_eq!(decoded.file.uncertainty.exposure_origin_set, set);
    assert!(serde_json::from_str::<UncertaintyRecord>(r#"{"exposure_origin_sd":-0.1}"#).is_err());
}

#[test]
fn probe_uncertainty_metadata_round_trips_and_legacy_values_default_to_conditional() {
    use looklab_model::file::{
        CalibrationCovarianceState, ProbeUncertaintyMethod, UncertaintyRecord,
    };
    let legacy: UncertaintyRecord = serde_json::from_str(r#"{}"#).unwrap();
    assert_eq!(
        legacy.probe_uncertainty_method,
        ProbeUncertaintyMethod::ConditionalRidge
    );
    assert!(
        legacy.probe_model_error_ref.is_none() && legacy.probe_model_error_post_ref.is_none(),
        "a file written before the moment was recorded reads as not recorded"
    );

    let mut document = LookDocument::from_look(
        identity("probe-method", "1.0.0").unwrap(),
        Look::colorimetric(),
    )
    .unwrap();
    document.file.uncertainty.probe_uncertainty_method = ProbeUncertaintyMethod::Joint;
    document.file.uncertainty.calibration_covariance = CalibrationCovarianceState::PartialDelta;
    let decoded = LookDocument::decode(&document.encode().unwrap()).unwrap();
    assert_eq!(
        decoded.file.uncertainty.probe_uncertainty_method,
        ProbeUncertaintyMethod::Joint
    );
    assert_eq!(
        decoded.file.uncertainty.calibration_covariance,
        CalibrationCovarianceState::PartialDelta
    );
}

#[test]
fn uncertainty_dimensions_are_checked() {
    use looklab_model::{Density, ProbeCovariance, UncertaintyData, probes};

    let wrong = ProbeCovariance::new(2, vec![0.0; 17]);
    assert!(wrong.is_err());
    let document =
        LookDocument::from_look(identity("unc2", "1.0.0").unwrap(), decorated()).expect("document");
    let wrong_density = UncertaintyData {
        probe_cov: None,
        probe_cov_post: None,
        post_covariance_states: Vec::new(),
        probe_sampling_covariance: Vec::new(),
        probe_model_error: None,
        probe_model_error_post: None,
        fit_covariance: Default::default(),
        band_factor: Default::default(),
        probe_bias: None,
        probe_sigma: None,
        probe_sigma_post: None,
        probe_pre_reliable: None,
        support: None,
        density: Some(Density::new(vec![1.0; probes::V1_PROBE_COUNT - 1]).unwrap()),
    };
    assert!(document.clone().with_uncertainty(wrong_density).is_err());
    let wrong_covariance = UncertaintyData {
        probe_cov: Some(
            ProbeCovariance::new(
                probes::V1_PROBE_COUNT - 1,
                vec![0.0; (probes::V1_PROBE_COUNT - 1) * 9],
            )
            .unwrap(),
        ),
        probe_cov_post: None,
        post_covariance_states: Vec::new(),
        probe_sampling_covariance: Vec::new(),
        probe_model_error: None,
        probe_model_error_post: None,
        fit_covariance: Default::default(),
        band_factor: Default::default(),
        probe_bias: None,
        probe_sigma: None,
        probe_sigma_post: None,
        probe_pre_reliable: None,
        support: None,
        density: None,
    };
    assert!(document.with_uncertainty(wrong_covariance).is_err());
}

#[test]
fn negative_tone_slopes_are_rejected() {
    let mut beta = [0.0_f64; TONE_COEFS];
    beta[0] = -1.0;
    assert!(Tone::spline(0.0, beta).is_err());
    assert!(Tone::colorimetric(&TONE_KNOTS).is_ok());
    assert!(Tone::colorimetric(&[0.0; 4]).is_err());
}
