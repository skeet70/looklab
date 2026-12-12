// SPDX-License-Identifier: AGPL-3.0-or-later
//! `looklab fit`: fit one Look from sample blobs, write the `.looklab` file and
//! report per-image verdicts plus held-out error.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Args;
use looklab_color::{Rgb, RgbSpace, Xyz};
use looklab_export::{DeltaStats, checked_appearance};
use looklab_fit::{
    ExposureModeId, FitImage, FitOptions, FitResult, OutlierReason, StationarityCertificate,
    Verdict, fit,
};
use looklab_model::file::{BodyProvenance, Provenance, Regularization, RootProvenance};
use looklab_model::solve::ucs_of_xyz;
use looklab_model::{
    LookDocument, ProbeCovariance, ProbeScalars, UncertaintyData, output_encode_clip,
};
use looklab_samples::OutputSpace;

use crate::body_transform::TransformFile;
use crate::util;

#[derive(Debug, Args)]
pub struct FitArgs {
    /// Directory of `.llsamp` blobs.
    #[arg(long)]
    pub samples: PathBuf,
    /// Transform YAML, or `from-metadata` for `<samples>/transform.yaml`.
    #[arg(long)]
    pub transform: String,
    #[arg(long)]
    pub look_slug: String,
    #[arg(long, default_value = "0.1.0")]
    pub look_version: String,
    /// Body id recorded in provenance when the transform file has none.
    #[arg(long, default_value = "unknown/unknown")]
    pub body: String,
    /// Images kept out of the fit and scored afterwards.
    #[arg(long, default_value_t = 0)]
    pub holdout: usize,
    #[arg(long, default_value_t = 0x5eed)]
    pub seed: u64,
    #[arg(long)]
    pub out: PathBuf,
    /// Directory of body YAML files used to resolve the Look's film simulation.
    #[arg(long, default_value = "data/bodies")]
    pub bodies_dir: PathBuf,
}

pub fn run(args: &FitArgs) -> Result<()> {
    let transform_path = util::transform_path(&args.transform, &args.samples)
        .unwrap_or_else(|| PathBuf::from(&args.transform));
    let transform = TransformFile::load(&transform_path)?;
    refuse_monochrome(args, &transform)?;

    let files = util::samples_in(&args.samples)?;
    let mut images = Vec::with_capacity(files.len());
    let mut skipped = 0;
    for file in &files {
        let name = file_name(file);
        let loaded = util::catch_file(file, "sample decode", || {
            let bytes =
                std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
            let samples = looklab_samples::decode(&bytes)
                .with_context(|| format!("decoding {}", file.display()))?;
            let matrix = transform.image_matrix(&name, samples.header().wb_multipliers)?;
            // `exposure_hint_ev` is an absolute EV at ISO 100, not the fit's
            // relative prior mean `x_meta` (docs/02 §2).
            let mut image = FitImage::new(samples, matrix);
            image.exposure_hint = 0.0;
            image.exposure_mode = ExposureModeId(0);
            Ok((name.clone(), image))
        });
        match loaded {
            util::FileResult::Done(image) => images.push(image),
            util::FileResult::Failed => skipped += 1,
        }
    }
    if skipped > 0 {
        println!("skipped {skipped} undecodable file(s)");
    }
    if images.is_empty() {
        bail!("no decodable samples in {}", args.samples.display());
    }
    if args.holdout >= images.len() {
        bail!(
            "cannot hold out {} of {} images",
            args.holdout,
            images.len()
        );
    }

    let split = images.len() - args.holdout;
    let (train, held_out) = images.split_at(split);
    let train_images: Vec<FitImage> = train.iter().map(|(_, image)| image.clone()).collect();
    let options = FitOptions {
        seed: args.seed,
        ..FitOptions::default()
    };
    let result = fit(&train_images, &options).context("fitting the Look")?;
    if !result.diagnostics.converged {
        let termination = result
            .diagnostics
            .stationarity
            .map(|report| match report.certificate {
                StationarityCertificate::CertifiedStationary { .. } => "stationary",
                StationarityCertificate::CertifiedNonstationary { .. } => "nonstationary",
                StationarityCertificate::Unresolved { termination } => termination.label(),
            })
            .unwrap_or("none");
        bail!(
            "fit did not converge after {} evaluations (certificate: {termination}); no look document written",
            result.diagnostics.evaluations
        );
    }

    let document = build_document(args, &transform, &result, train)?;
    let bytes = document.encode().context("encoding the look file")?;
    let written = crate::write(&args.out, &bytes)?;

    println!(
        "fit: {} image(s), {} held out, {} samples, sweeps {}, cost {:.3}",
        train.len(),
        held_out.len(),
        train
            .iter()
            .map(|(_, image)| image.samples.n())
            .sum::<usize>(),
        result.diagnostics.sweeps,
        result.diagnostics.final_cost
    );
    for ((name, _), stats) in train.iter().zip(&result.image_stats) {
        println!(
            "  {name}: {} (rms ΔE {:.2}, z {:.2}{})",
            verdict_label(stats.verdict),
            stats.rms_de,
            stats.z,
            stats
                .reason
                .map(|reason| format!(", {}", reason_label(reason)))
                .unwrap_or_default()
        );
    }
    println!(
        "  quarantined {}, down-weighted {}",
        result.diagnostics.quarantined, result.diagnostics.down_weighted
    );
    println!("wrote {} ({written} bytes)", args.out.display());

    if !held_out.is_empty() {
        print_held_out(&document, &result, held_out)?;
    }
    Ok(())
}

/// # Errors
/// A monochrome sim matches the Look slug, or the body's schema is invalid.
fn refuse_monochrome(args: &FitArgs, transform: &TransformFile) -> Result<()> {
    let body = transform.body.as_deref().unwrap_or(args.body.as_str());
    let path = args
        .bodies_dir
        .join(format!("{}.yaml", body.replace('/', "-")));
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(());
    };
    let schema = looklab_schema::validate_control_schema(&text)
        .map_err(|errors| anyhow::anyhow!("{}: {errors:?}", path.display()))?;
    for sim in schema.epochs.iter().flat_map(|epoch| &epoch.native_sims) {
        if sim.monochrome
            && (sim.key.as_str() == args.look_slug || sim.look.as_str() == args.look_slug)
        {
            bail!(
                "{} is a monochrome film simulation: B&W renders aren't supported yet",
                sim.key
            );
        }
    }
    Ok(())
}

fn build_document(
    args: &FitArgs,
    transform: &TransformFile,
    result: &FitResult,
    train: &[(String, FitImage)],
) -> Result<LookDocument> {
    let identity = looklab_model::file::identity(&args.look_slug, &args.look_version)?;
    let mut document = LookDocument::from_look(identity, result.look.clone())?;
    document.file.regularization = Regularization::recorded(
        result.lambdas.tone,
        result.lambdas.tint,
        result.lambdas.grl,
        result.lambdas.residual,
    );

    let count = result.probes.probes.len();
    let mut covariance = Vec::with_capacity(count * 9);
    let mut covariance_post = Vec::with_capacity(count * 9);
    let mut bias = Vec::with_capacity(count);
    let mut sigma = Vec::with_capacity(count);
    let mut sigma_post = Vec::with_capacity(count);
    let mut reliable = Vec::with_capacity(count);
    let mut support = Vec::with_capacity(count);
    let mut density = Vec::with_capacity(count);
    for probe in &result.probes.probes {
        for row in &probe.covariance {
            covariance.extend_from_slice(row);
        }
        for row in &probe.post_covariance {
            covariance_post.extend_from_slice(row);
        }
        bias.push(probe.bias_de);
        sigma.push(probe.sigma_de);
        sigma_post.push(probe.post_sigma_de);
        reliable.push(if probe.pre_clip_reliable { 1.0 } else { 0.0 });
        support.push(if probe.supported && probe.supported_evidence {
            1.0
        } else {
            0.0
        });
        density.push(probe.density);
    }
    let uncertainty = UncertaintyData {
        probe_cov: Some(ProbeCovariance::new(count, covariance)?),
        probe_cov_post: Some(ProbeCovariance::new(count, covariance_post)?),
        post_covariance_states: result
            .probes
            .probes
            .iter()
            .map(|probe| probe.post_covariance_state)
            .collect(),
        probe_sampling_covariance: result
            .probes
            .probes
            .iter()
            .map(|probe| probe.sampling_covariance)
            .collect(),
        probe_model_error: Some(ProbeCovariance::new(
            count,
            result
                .probes
                .probes
                .iter()
                .flat_map(|probe| probe.model_error.pre.into_iter().flatten())
                .collect(),
        )?),
        probe_model_error_post: Some(ProbeCovariance::new(
            count,
            result
                .probes
                .probes
                .iter()
                .flat_map(|probe| probe.model_error.post.into_iter().flatten())
                .collect(),
        )?),
        fit_covariance: result
            .probes
            .probes
            .first()
            .map_or_else(Default::default, |probe| probe.fit_covariance),
        band_factor: result
            .probes
            .probes
            .first()
            .map_or_else(Default::default, |probe| probe.band_factor),
        probe_bias: Some(ProbeScalars::new(bias)?),
        probe_sigma: Some(ProbeScalars::new(sigma)?),
        probe_sigma_post: Some(ProbeScalars::new(sigma_post)?),
        probe_pre_reliable: Some(ProbeScalars::new(reliable)?),
        support: Some(ProbeScalars::new(support)?),
        density: Some(looklab_model::Density::new(density)?),
    };
    document = document.with_uncertainty(uncertainty)?;
    document.file.uncertainty.probe_uncertainty_method = result
        .probes
        .probes
        .first()
        .map_or_else(Default::default, |probe| probe.uncertainty_method);
    document.file.uncertainty.calibration_covariance = result
        .probes
        .probes
        .first()
        .map_or_else(Default::default, |probe| probe.calibration_covariance);

    let mut prep_versions: Vec<u32> = train
        .iter()
        .map(|(_, image)| image.samples.header().prep_version.get())
        .collect();
    prep_versions.sort_unstable();
    prep_versions.dedup();
    document.file.provenance = Provenance {
        bodies: vec![BodyProvenance {
            body: transform.body.clone().unwrap_or_else(|| args.body.clone()),
            epoch_map_version: 0,
            epochs: Vec::new(),
            input_transform_version: transform.version,
            realization_params_version: 0,
            control_response_version: 0,
            clip_k: result.realization.clip_k,
            images: train.len() as u32,
            credentials: 1,
        }],
        root: RootProvenance {
            admissions: Vec::new(),
            anchor_version: String::new(),
        },
        base: None,
        needs_rebase: false,
        community_snapshot_version: 0,
        prep_versions,
        created: util::now_rfc3339(),
        software: format!("looklab-cli {}", env!("CARGO_PKG_VERSION")),
    };
    Ok(document)
}

fn print_held_out(
    document: &LookDocument,
    result: &FitResult,
    held_out: &[(String, FitImage)],
) -> Result<()> {
    let look = document
        .layers
        .as_ref()
        .context("the fitted document has no layers")?;
    let clip_k = result.realization.clip_k;
    for (name, image) in held_out {
        let set = &image.samples;
        let space = rgb_space(set.header().output_space);
        let mut errors = Vec::with_capacity(set.n());
        let mut skipped = 0usize;
        for (in_rgb, out_rgb) in set.in_rgb().iter().zip(set.out_rgb()) {
            let xyz = Xyz::from_array(image.transform.mul_vec(in_rgb.map(f64::from)));
            if checked_appearance(look, xyz).is_err() {
                skipped += 1;
                continue;
            }
            let predicted = output_encode_clip(look.eval(xyz), space, clip_k);
            let target_xyz = space.rgb_linear_to_xyz(Rgb::from_array(out_rgb.map(f64::from)));
            let target = ucs_of_xyz(target_xyz);
            let delta = looklab_color::ucs::delta_e_ucs(predicted, target);
            if delta.is_finite() {
                errors.push(delta);
            }
        }
        let stats = DeltaStats::from_values(errors);
        let skipped = if skipped > 0 {
            format!(", skipped {skipped}")
        } else {
            String::new()
        };
        println!(
            "  held-out {name}: n {} median {:.2} p95 {:.2} max {:.2}{skipped}",
            stats.count, stats.median, stats.p95, stats.max
        );
    }
    Ok(())
}

fn rgb_space(space: OutputSpace) -> RgbSpace {
    match space {
        OutputSpace::Srgb => RgbSpace::Srgb,
        OutputSpace::AdobeRgb => RgbSpace::AdobeRgb,
    }
}

fn verdict_label(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Accept => "accept",
        Verdict::DownWeight => "down-weight",
        Verdict::Quarantine => "quarantine",
    }
}

fn reason_label(reason: OutlierReason) -> &'static str {
    match reason {
        OutlierReason::ExposureLike => "exposure-like residual",
        OutlierReason::HueUniformCast => "uniform hue cast",
        OutlierReason::ShoulderOnly => "shoulder-only residual",
        OutlierReason::ContentCorrelated => "content-correlated residual",
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use looklab_color::ucs::Ucs;
    use looklab_fit::{
        Density, Diagnostics, ProbeEstimate, ProbeUncertainty, Realization, StageLambdas,
    };
    use looklab_model::file::RegularizationStatus;

    #[test]
    fn fitted_document_records_endpoint_look_strengths_including_zero() {
        let args = FitArgs {
            samples: PathBuf::new(),
            transform: String::new(),
            look_slug: "test".to_owned(),
            look_version: "1.0.0".to_owned(),
            body: "test/body".to_owned(),
            holdout: 0,
            seed: 0,
            out: PathBuf::new(),
            bodies_dir: PathBuf::new(),
        };
        let transform = TransformFile {
            format: crate::body_transform::FORMAT.to_owned(),
            version: 1,
            body: None,
            cct: None,
            camera_to_xyz: None,
            color_matrices: Vec::new(),
            forward_matrices: Vec::new(),
            per_image: Vec::new(),
        };
        let probe_set = looklab_model::probes::v1();
        let look = looklab_model::Look::colorimetric_spline().expect("look");
        let mut result = FitResult {
            realization: Realization {
                clip_k: look.clip.k,
                exposure_offsets: Vec::new(),
            },
            look,
            output_space: RgbSpace::Srgb,
            images: Vec::new(),
            lambdas: StageLambdas {
                tone: 1.25,
                tint: 2.5,
                grl: 3.75,
                residual: 0.0,
                response_tone: 10.0,
                response_tint: 20.0,
                response_chroma: 30.0,
                response_hue: 40.0,
                response_lightness: 50.0,
                response_wb: 60.0,
            },
            probes: ProbeUncertainty {
                exposure_origin_sd: None,
                probes: probe_set
                    .probes
                    .iter()
                    .enumerate()
                    .map(|(index, _)| ProbeEstimate {
                        uncertainty_method: Default::default(),
                        calibration_covariance: Default::default(),
                        fit_covariance: Default::default(),
                        band_factor: Default::default(),
                        sampling_covariance: Default::default(),
                        post_covariance_state: Default::default(),
                        id_hint: index,
                        ucs: Ucs::new(50.0, 0.0, 0.0),
                        covariance: [[0.0; 3]; 3],
                        prior_covariance: None,
                        sigma_de: 0.0,
                        post_ucs: Ucs::new(50.0, 0.0, 0.0),
                        post_covariance: [[0.0; 3]; 3],
                        model_error: Default::default(),
                        post_sigma_de: 0.0,
                        bias_de: 0.0,
                        pre_clip_reliable: false,
                        gamut_edge: false,
                        density: 1.0,
                        supported_sigma: false,
                        supported_density: false,
                        supported_clusters: false,
                        supported_bias: false,
                        supported_evidence: false,
                        supported: false,
                        support_withheld: false,
                        clusters: 0,
                    })
                    .collect(),
                ids: probe_set
                    .probes
                    .iter()
                    .map(|probe| probe.id.clone())
                    .collect(),
                supported_fraction: 0.0,
            },
            density: Density {
                s_bins: 1,
                hue_bins: 1,
                c_bins: 1,
                counts: vec![1.0],
                total: 1.0,
                floor: 0.0,
            },
            image_stats: Vec::new(),
            diagnostics: Diagnostics::default(),
            control_response: None,
            excluded: Vec::new(),
        };
        for [tone, tint, grl, residual] in [[1.25, 2.5, 3.75, 4.125], [0.0; 4]] {
            result.lambdas.tone = tone;
            result.lambdas.tint = tint;
            result.lambdas.grl = grl;
            result.lambdas.residual = residual;
            let document = build_document(&args, &transform, &result, &[]).expect("document");
            let decoded =
                LookDocument::decode(&document.encode().expect("encode")).expect("decode");
            let regularization = decoded.file.regularization;
            assert_eq!(regularization.status, Some(RegularizationStatus::Recorded));
            assert_eq!(regularization.lambda_t, tone);
            assert_eq!(regularization.lambda_n, tint);
            assert_eq!(regularization.lambda_grl, grl);
            assert_eq!(regularization.lambda_res, residual);
        }
    }
}
