// SPDX-License-Identifier: AGPL-3.0-or-later
//! Published-version uncertainty: image bootstrap, leave-one-body-out disagreement, and support (docs/02 §5).

use looklab_color::RgbSpace;
use looklab_model::realization::ControlResponseModel;
use looklab_model::{Look, LookInput};
use looklab_samples::OutputSpace;

use crate::hierarchical::BodyGroup;
use crate::model_error::{ModelErrorField, estimate_model_error};
use crate::problem::Xorshift;
use crate::types::{
    Density, FitImage, FitOptions, FitResult, ImageIntent, PreviousSupport, ProbeEstimate,
    ProbeUncertainty, Result, StationarityCertificate,
};

pub const BOOTSTRAP_RESAMPLES: usize = 32;

pub type Cov3 = [[f64; 3]; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UncertaintyMethod {
    Bootstrap,
    Sandwich,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BootstrapAbsence {
    NotRequested,
    InsufficientDraws,
    EmptyDraw {
        index: usize,
    },
    UncertifiedDraw {
        index: usize,
        certificate: Option<StationarityCertificate>,
    },
    IncompleteSandwich,
    InvalidCovariance,
    BelowSandwichTraceFloor,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DisagreementAbsence {
    NotRequested,
    InsufficientBodies,
    EmptyFold {
        index: usize,
    },
    UncertifiedFold {
        index: usize,
        certificate: Option<StationarityCertificate>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BootstrapOptions {
    pub resamples: usize,
    pub seed: u64,
    pub leave_one_body_out: bool,
}

impl Default for BootstrapOptions {
    fn default() -> Self {
        Self {
            resamples: BOOTSTRAP_RESAMPLES,
            seed: 0xb007_57a9_0f1e_2d3c,
            leave_one_body_out: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PublishedUncertainty {
    pub probes: ProbeUncertainty,
    pub fit_method: UncertaintyMethod,
    pub bootstrap_absence: Option<BootstrapAbsence>,
    pub fit_covariance: Vec<Cov3>,
    pub disagreement: Vec<Cov3>,
    pub disagreement_absence: Option<DisagreementAbsence>,
    pub model: ModelErrorField,
}

fn space_of(output: OutputSpace) -> RgbSpace {
    match output {
        OutputSpace::Srgb => RgbSpace::Srgb,
        OutputSpace::AdobeRgb => RgbSpace::AdobeRgb,
    }
}

fn predictions(look: &Look) -> Vec<looklab_color::ucs::Ucs> {
    looklab_model::probes::v1()
        .probes
        .iter()
        .map(|probe| look.eval(probe.xyz))
        .collect()
}

fn covariance(rows: &[Vec<looklab_color::ucs::Ucs>]) -> Vec<Cov3> {
    if rows.len() < 2 {
        return Vec::new();
    }
    let probes = rows[0].len();
    let mut means = vec![[0.0_f64; 3]; probes];
    for row in rows {
        for (index, value) in row.iter().enumerate() {
            means[index][0] += value.j;
            means[index][1] += value.a;
            means[index][2] += value.b;
        }
    }
    for mean in &mut means {
        for value in mean {
            *value /= rows.len() as f64;
        }
    }
    let scale = 1.0 / (rows.len() - 1) as f64;
    let mut out = vec![[[0.0_f64; 3]; 3]; probes];
    for row in rows {
        for (index, value) in row.iter().enumerate() {
            let delta = [
                value.j - means[index][0],
                value.a - means[index][1],
                value.b - means[index][2],
            ];
            for a in 0..3 {
                for b in 0..3 {
                    out[index][a][b] += scale * delta[a] * delta[b];
                }
            }
        }
    }
    out
}

fn refit(
    _look: &Look,
    images: &[FitImage],
    options: &FitOptions,
    model: Option<&ControlResponseModel>,
) -> Result<FitResult> {
    crate::fit::run_quick(images, options, None, model)
}

fn certified_predictions(
    result: &FitResult,
) -> std::result::Result<Vec<looklab_color::ucs::Ucs>, Option<StationarityCertificate>> {
    let certificate = result
        .diagnostics
        .stationarity
        .map(|report| report.certificate);
    if result.diagnostics.converged
        && certificate.is_some_and(StationarityCertificate::is_certified_stationary)
    {
        Ok(predictions(&result.look))
    } else {
        Err(certificate)
    }
}

/// `Σ_fit` is the bootstrap covariance when available, else the sandwich; `Σ_total` adds the leave-one-body-out disagreement.
#[allow(clippy::too_many_arguments)]
pub fn published_uncertainty(
    look: &Look,
    images: &[FitImage],
    groups: &[BodyGroup],
    sandwich: &ProbeUncertainty,
    density: &Density,
    options: &FitOptions,
    bootstrap: &BootstrapOptions,
    clip_k: f64,
    previous: Option<&PreviousSupport>,
    model: Option<&ControlResponseModel>,
) -> Result<PublishedUncertainty> {
    let space = images.first().map_or(RgbSpace::Srgb, |image| {
        space_of(image.samples.header().output_space)
    });
    let covariances =
        estimate_refit_covariances(look, images, groups, sandwich, options, bootstrap, model)?;
    let model = estimate_model_error(images, groups, model, options, clip_k)?;
    Ok(compose_published_uncertainty(
        covariances,
        look,
        sandwich,
        density,
        options,
        space,
        clip_k,
        previous,
        model,
    ))
}

struct RefitCovariances {
    fit_method: UncertaintyMethod,
    bootstrap_absence: Option<BootstrapAbsence>,
    fit_covariance: Vec<Cov3>,
    disagreement: Vec<Cov3>,
    disagreement_absence: Option<DisagreementAbsence>,
}

fn estimate_refit_covariances(
    look: &Look,
    images: &[FitImage],
    groups: &[BodyGroup],
    sandwich: &ProbeUncertainty,
    options: &FitOptions,
    bootstrap: &BootstrapOptions,
    model: Option<&ControlResponseModel>,
) -> Result<RefitCovariances> {
    let mut rng = Xorshift::new(bootstrap.seed ^ 0x6d5a_56b1_1c37_9f03);
    let mut bootstrap_rows = Vec::new();
    let mut bootstrap_absence = match bootstrap.resamples {
        0 => Some(BootstrapAbsence::NotRequested),
        _ if sandwich.probes.is_empty() => Some(BootstrapAbsence::IncompleteSandwich),
        1 => Some(BootstrapAbsence::InsufficientDraws),
        _ => None,
    };
    for index in 0..bootstrap.resamples {
        if bootstrap_absence.is_some() {
            break;
        }
        let mut sample = Vec::with_capacity(images.len());
        if groups.len() >= 2 {
            for _ in 0..groups.len() {
                let group = &groups[rng.below(groups.len())];
                for index in &group.images {
                    sample.push(images[*index].clone());
                }
            }
        } else {
            for _ in 0..images.len() {
                sample.push(images[rng.below(images.len())].clone());
            }
        }
        if sample.is_empty() {
            bootstrap_absence = Some(BootstrapAbsence::EmptyDraw { index });
            break;
        }
        let result = refit(look, &sample, options, model)?;
        match certified_predictions(&result) {
            Ok(row) => bootstrap_rows.push(row),
            Err(certificate) => {
                bootstrap_absence = Some(BootstrapAbsence::UncertifiedDraw { index, certificate });
                break;
            }
        }
    }
    let boot = if bootstrap_absence.is_none() {
        covariance(&bootstrap_rows)
    } else {
        Vec::new()
    };

    let mut leave_one_out_rows = Vec::new();
    let require_disagreement = bootstrap.leave_one_body_out && groups.len() > 1;
    let mut disagreement_absence = if !bootstrap.leave_one_body_out {
        Some(DisagreementAbsence::NotRequested)
    } else if groups.len() < 2 {
        Some(DisagreementAbsence::InsufficientBodies)
    } else {
        None
    };
    if require_disagreement {
        for (index, group) in groups.iter().enumerate() {
            let kept: Vec<FitImage> = images
                .iter()
                .enumerate()
                .filter(|(index, _)| !group.images.contains(index))
                .map(|(_, image)| image.clone())
                .filter(|image| image.intent == ImageIntent::Native)
                .collect();
            if kept.is_empty() {
                disagreement_absence = Some(DisagreementAbsence::EmptyFold { index });
                break;
            }
            let result = refit(look, &kept, options, model)?;
            match certified_predictions(&result) {
                Ok(row) => leave_one_out_rows.push(row),
                Err(certificate) => {
                    disagreement_absence =
                        Some(DisagreementAbsence::UncertifiedFold { index, certificate });
                    break;
                }
            }
        }
    }
    let disagreement = if disagreement_absence.is_none() {
        covariance(&leave_one_out_rows)
    } else {
        Vec::new()
    };

    let trace = |covariance: &Cov3| covariance[0][0] + covariance[1][1] + covariance[2][2];
    let boot_trace: f64 = boot.iter().map(trace).sum();
    let sandwich_trace: f64 = sandwich
        .probes
        .iter()
        .map(|probe| {
            let sigma = probe.band_sigma();
            sigma * sigma
        })
        .sum();
    // A prior-dominated pool makes every resample land on the same Look, so the
    // bootstrap collapses to zero while the prior floor still carries variance.
    if bootstrap_absence.is_none() {
        bootstrap_absence = if !sandwich
            .probes
            .first()
            .is_some_and(|probe| probe.fit_covariance.is_complete())
        {
            Some(BootstrapAbsence::IncompleteSandwich)
        } else if boot.len() != predictions(look).len()
            || !boot_trace.is_finite()
            || !sandwich_trace.is_finite()
        {
            Some(BootstrapAbsence::InvalidCovariance)
        } else if boot_trace < 0.05 * sandwich_trace.max(1e-12) {
            Some(BootstrapAbsence::BelowSandwichTraceFloor)
        } else {
            None
        };
    }
    let use_bootstrap = bootstrap_absence.is_none();
    let (fit_method, fit_covariance) = if use_bootstrap {
        (UncertaintyMethod::Bootstrap, boot)
    } else if sandwich.probes.is_empty() {
        (UncertaintyMethod::Unavailable, Vec::new())
    } else {
        (
            UncertaintyMethod::Sandwich,
            sandwich
                .probes
                .iter()
                .map(|probe| probe.covariance)
                .collect(),
        )
    };

    Ok(RefitCovariances {
        fit_method,
        bootstrap_absence,
        fit_covariance,
        disagreement,
        disagreement_absence,
    })
}

#[allow(clippy::too_many_arguments)]
fn compose_published_uncertainty(
    covariances: RefitCovariances,
    look: &Look,
    sandwich: &ProbeUncertainty,
    density: &Density,
    options: &FitOptions,
    space: RgbSpace,
    clip_k: f64,
    previous: Option<&PreviousSupport>,
    model: ModelErrorField,
) -> PublishedUncertainty {
    let RefitCovariances {
        fit_method,
        bootstrap_absence,
        fit_covariance,
        disagreement,
        disagreement_absence,
    } = covariances;
    let use_bootstrap = fit_method == UncertaintyMethod::Bootstrap;
    let missing_disagreement = matches!(
        disagreement_absence,
        Some(DisagreementAbsence::EmptyFold { .. } | DisagreementAbsence::UncertifiedFold { .. })
    );

    // An uncertified main endpoint omits its probes. Do not turn that absence
    // into estimated zero-variance probes.
    if fit_method == UncertaintyMethod::Unavailable {
        return PublishedUncertainty {
            probes: sandwich.clone(),
            fit_method,
            bootstrap_absence,
            fit_covariance,
            disagreement,
            disagreement_absence,
            model,
        };
    }

    let probes_v1 = looklab_model::probes::v1();
    let mut probes = Vec::with_capacity(probes_v1.probes.len());
    for (index, probe) in probes_v1.probes.iter().enumerate() {
        let fit = fit_covariance.get(index).copied().unwrap_or([[0.0; 3]; 3]);
        let extra = disagreement.get(index).copied().unwrap_or([[0.0; 3]; 3]);
        let mut covariance = [[0.0_f64; 3]; 3];
        for a in 0..3 {
            for b in 0..3 {
                covariance[a][b] = fit[a][b] + extra[a][b];
            }
        }
        let sigma_de = (covariance[0][0] + covariance[1][1] + covariance[2][2])
            .max(0.0)
            .sqrt();
        let input = LookInput::new(probe.xyz);
        let local_density = density.at(input.s, input.h_in, input.c_in);
        let prediction = look.eval(probe.xyz);
        let chain = crate::predict::clip_jacobian(prediction, space, clip_k);
        let mut post_covariance = [[0.0_f64; 3]; 3];
        let mut sampling_covariance = looklab_model::file::ProbeSamplingCovariance::default();
        let band_factor = if use_bootstrap {
            Default::default()
        } else if let Some(estimate) = sandwich.probes.get(index) {
            sampling_covariance.pre = estimate.sampling_covariance.pre;
            estimate.band_factor
        } else {
            Default::default()
        };
        for a in 0..3 {
            for b in 0..3 {
                let mut sum = 0.0;
                for c in 0..3 {
                    for d in 0..3 {
                        sum += chain.0[a][c] * covariance[c][d] * chain.0[b][d];
                    }
                }
                post_covariance[a][b] = sum;
                for c in 0..3 {
                    for d in 0..3 {
                        sampling_covariance.post[a][b] +=
                            chain.0[a][c] * sampling_covariance.pre[c][d] * chain.0[b][d];
                    }
                }
            }
        }
        let post_sigma_de = (post_covariance[0][0] + post_covariance[1][1] + post_covariance[2][2])
            .max(0.0)
            .sqrt();
        let post_ucs = crate::predict::post_clip(look, probe.xyz, space, clip_k);
        let clusters = sandwich
            .probes
            .get(index)
            .map_or(0, |estimate| estimate.clusters);
        let bias_de = sandwich
            .probes
            .get(index)
            .map_or(0.0, |estimate| estimate.bias_de);
        probes.push(ProbeEstimate {
            id_hint: index,
            uncertainty_method: sandwich
                .probes
                .get(index)
                .map_or_else(Default::default, |probe| probe.uncertainty_method),
            calibration_covariance: sandwich
                .probes
                .get(index)
                .map_or_else(Default::default, |probe| probe.calibration_covariance),
            fit_covariance: sandwich
                .probes
                .get(index)
                .map_or_else(Default::default, |probe| probe.fit_covariance),
            band_factor,
            sampling_covariance,
            post_covariance_state: Default::default(),
            ucs: prediction,
            covariance,
            prior_covariance: sandwich
                .probes
                .get(index)
                .and_then(|probe| probe.prior_covariance),
            sigma_de,
            post_ucs,
            post_covariance,
            model_error: Default::default(),
            post_sigma_de,
            bias_de,
            pre_clip_reliable: false,
            gamut_edge: probe.id.as_str().split('-').nth(2) == Some("80"),
            density: local_density,
            supported_sigma: false,
            supported_density: false,
            supported_clusters: false,
            supported_bias: false,
            supported_evidence: false,
            supported: false,
            support_withheld: missing_disagreement
                || sandwich
                    .probes
                    .get(index)
                    .is_some_and(|estimate| estimate.support_withheld),
            clusters,
        });
    }
    let mut published = ProbeUncertainty {
        exposure_origin_sd: sandwich.exposure_origin_sd,
        probes,
        ids: probes_v1
            .probes
            .iter()
            .map(|probe| probe.id.clone())
            .collect(),
        supported_fraction: 0.0,
    };
    crate::model_error::apply_model_error(
        &mut published,
        &model,
        look,
        density,
        space,
        options,
        clip_k,
        previous,
    );
    PublishedUncertainty {
        probes: published,
        fit_method,
        bootstrap_absence,
        fit_covariance,
        disagreement,
        disagreement_absence,
        model,
    }
}

#[cfg(all(test, feature = "long-tests"))]
mod tests {
    use super::*;
    use looklab_schema::BodyId;

    #[test]
    fn uncertified_refits_preserve_only_available_uncertainty() {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            seed: 0x51e2_0014,
            images: 8,
            samples_per_image: 300,
            ..Default::default()
        });
        let options = FitOptions {
            seed: 11,
            max_samples_per_image: 1200,
            hessian_samples: 6000,
            max_sweeps: 256,
            sweep_budget: 2_000_000.0,
            exposure_prior_sd: 0.04,
            exposure_mode_prior_sd: 0.2,
            capture_wb_prior_sd: crate::CaptureWbPriorSd(0.008),
            body_wb_prior_sd: crate::BodyWbPriorSd(0.008),
            ..Default::default()
        };
        let result = crate::fit(&data.images, &options).expect("certified main fit");
        assert!(result.diagnostics.converged);
        assert!(
            result
                .probes
                .probes
                .first()
                .is_some_and(|probe| probe.fit_covariance.is_complete())
        );
        let model = estimate_model_error(
            &data.images,
            &[BodyGroup {
                body: BodyId::new("test/one").expect("id"),
                images: (0..8).collect(),
            }],
            None,
            &options,
            result.realization.clip_k,
        )
        .expect("valid model discrepancy");

        let groups = [
            BodyGroup {
                body: BodyId::new("test/first").expect("id"),
                images: (0..4).collect(),
            },
            BodyGroup {
                body: BodyId::new("test/second").expect("id"),
                images: (4..8).collect(),
            },
        ];
        let fallback_options = FitOptions {
            max_sweeps: 1,
            ..options
        };
        let bootstrap = BootstrapOptions {
            resamples: 2,
            seed: 0x5eed,
            leave_one_body_out: true,
        };
        let covariances = estimate_refit_covariances(
            &result.look,
            &data.images,
            &groups,
            &result.probes,
            &fallback_options,
            &bootstrap,
            None,
        )
        .expect("refits");
        let fallback = compose_published_uncertainty(
            covariances,
            &result.look,
            &result.probes,
            &result.density,
            &options,
            result.output_space,
            result.realization.clip_k,
            None,
            model.clone(),
        );
        assert_eq!(fallback.fit_method, UncertaintyMethod::Sandwich);
        assert!(
            matches!(
                fallback.bootstrap_absence,
                Some(BootstrapAbsence::UncertifiedDraw { index: 0, certificate })
                    if !certificate.is_some_and(StationarityCertificate::is_certified_stationary)
            ),
            "{:?}",
            fallback.bootstrap_absence
        );
        assert!(
            matches!(
                fallback.disagreement_absence,
                Some(DisagreementAbsence::UncertifiedFold { index: 0, certificate })
                    if !certificate.is_some_and(StationarityCertificate::is_certified_stationary)
            ),
            "{:?}",
            fallback.disagreement_absence
        );
        assert_eq!(
            fallback.fit_covariance,
            result
                .probes
                .probes
                .iter()
                .map(|probe| probe.covariance)
                .collect::<Vec<_>>()
        );
        assert!(fallback.disagreement.is_empty());
        assert_eq!(fallback.probes.probes.len(), result.probes.probes.len());
        assert!(
            fallback
                .probes
                .probes
                .iter()
                .all(|probe| probe.support_withheld && !probe.supported)
        );

        let unresolved = crate::fit(&data.images, &fallback_options).expect("uncertified fit");
        assert!(!unresolved.diagnostics.converged);
        assert!(unresolved.probes.probes.is_empty());
        let covariances = estimate_refit_covariances(
            &unresolved.look,
            &data.images,
            &groups,
            &unresolved.probes,
            &fallback_options,
            &BootstrapOptions {
                leave_one_body_out: false,
                ..bootstrap
            },
            None,
        )
        .expect("unavailable refits");
        let unavailable = compose_published_uncertainty(
            covariances,
            &unresolved.look,
            &unresolved.probes,
            &unresolved.density,
            &options,
            unresolved.output_space,
            unresolved.realization.clip_k,
            None,
            model,
        );
        assert_eq!(unavailable.fit_method, UncertaintyMethod::Unavailable);
        assert_eq!(
            unavailable.bootstrap_absence,
            Some(BootstrapAbsence::IncompleteSandwich)
        );
        assert!(unavailable.probes.probes.is_empty());
        assert!(unavailable.fit_covariance.is_empty());
        assert_eq!(unavailable.probes.supported_fraction, 0.0);
    }
}
