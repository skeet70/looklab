// SPDX-License-Identifier: AGPL-3.0-or-later

use std::num::NonZeroUsize;
use std::process::Command;

use looklab_model::realization::{ControlResponseModel, ControlValue, Settings};
use looklab_schema::{ControlKey, SimKey};

use super::super::{
    BodyPin, FamilyMode, HeldOutEvidence, ProbeCovarianceAbsence, fit_hierarchical,
    fit_realizations,
};
use super::*;
use crate::synth::{MultiBodyConfig, multi_body};
use crate::types::{FitOptions, ImageIntent, ImageWeights};

mod native_stage_tests;

fn fixture(controlled: bool) -> HierInput {
    let mut input = multi_body(&MultiBodyConfig {
        images_per_body: 1,
        samples_per_image: 12,
        firmware: 2,
        ..MultiBodyConfig::default()
    })
    .body_data();
    let realization = &mut input.bodies[0].realizations[0];
    realization.images[0].image.exposure_hint = -0.0;
    let image = &mut realization.images[0].image;
    image.stage_weights.native_look = Some(ImageWeights {
        trust_weight: 0.9,
        sample_trust: Some(vec![0.75; image.samples.n()].into()),
        duplicates: 1,
    });
    if controlled {
        let schema = looklab_schema::validate_control_schema(include_str!(
            "../../../../../data/bodies/fujifilm-x-t5.yaml"
        ))
        .unwrap();
        let sim = SimKey::new("provia").unwrap();
        let mut model = ControlResponseModel::zeroed(&schema, 1, &sim, 1).unwrap();
        model.body = realization.id.body.clone();
        realization.id.native_sim = sim;
        let mut settings = Settings::new();
        for control in &model.controls {
            settings.set(control.key.clone(), control.default.clone());
        }
        for control in &model.wb.controls {
            settings.set(control.key.clone(), control.default.clone());
        }
        realization.images[0].image.settings = settings.clone();
        settings.set(ControlKey::new("color").unwrap(), ControlValue::Step(2));
        let mut recipe = realization.images[0].clone();
        recipe.image.settings = settings;
        recipe.image.intent = ImageIntent::Recipe;
        realization.images.push(recipe);
        realization.model = Some(model);
    }
    input
}

#[test]
fn holdout_groups_preserve_legacy_replay_shape() {
    use ciborium::value::Value;

    let input = fixture(false);
    let mut image = input.bodies[0].realizations[0].images[0].image.clone();
    for group in [None, Some(crate::HoldoutGroupId::new([17; 32]))] {
        image.holdout_group = group;
        let mut bytes = Vec::new();
        ciborium::into_writer(&image, &mut bytes).unwrap();
        let Value::Map(entries) = ciborium::from_reader::<Value, _>(bytes.as_slice()).unwrap()
        else {
            panic!("expected image map");
        };
        assert_eq!(
            entries
                .iter()
                .any(|(key, _)| key.as_text() == Some("holdout_group")),
            group.is_some()
        );
        let decoded: crate::FitImage = ciborium::from_reader(bytes.as_slice()).unwrap();
        assert_eq!(decoded.holdout_group, group);
    }
}

#[expect(clippy::disallowed_types, reason = "native replay timings")]
fn run_originals(controlled: bool) {
    let mut input = fixture(controlled);
    let options = HierOptions {
        fit: FitOptions {
            max_sweeps: 1,
            recipe_sweeps: 1,
            sweep_budget: f64::INFINITY,
            run_gcv: false,
            fit_residual: false,
            ..FitOptions::default()
        },
        outer_iterations: 1,
        body_iterations: 1,
        threads: FitThreads::SERIAL,
        ..HierOptions::default()
    };
    let start = Instant::now();
    let fit = fit_hierarchical(&input, &options).unwrap();
    let elapsed = start.elapsed().as_secs_f64();
    assert_eq!(fit.families.len(), 2);
    for family in &fit.families {
        assert_eq!(
            family.probe_covariance_absence,
            Some(ProbeCovarianceAbsence::UncertifiedEndpoint)
        );
        assert!(family.probes.probes.is_empty());
        assert_eq!(family.held_out, HeldOutEvidence::Unavailable);
    }
    if controlled {
        assert!(
            fit.realizations
                .iter()
                .any(|realization| realization.model.is_some() && realization.recipe_fitted)
        );
    }
    println!(
        "original controlled={controlled} phase=hierarchical wall_seconds={elapsed:.6} sha256={}",
        digest(&fit).unwrap()
    );

    let pinned_lambdas = fit
        .families
        .iter()
        .map(|family| (family.target.clone(), family.lambdas))
        .collect();
    let pinned_sigma = fit.estimated_noise;
    for (family, fitted) in input.families.iter_mut().zip(fit.families) {
        family.mode = FamilyMode::Pinned(Box::new(fitted.look));
    }
    let mut options = HierOptions {
        body_pin: BodyPin::Native(fit.state.bodies),
        firmware: fit.state.firmware,
        pinned_lambdas,
        pinned_sigma,
        ..options
    };
    if controlled {
        options.resume = Some(fit_realizations_impl(&input, &options).unwrap().state);
    }
    let start = Instant::now();
    let fit = fit_realizations(&input, &options).unwrap();
    println!(
        "original controlled={controlled} phase=realizations wall_seconds={:.6} sha256={}",
        start.elapsed().as_secs_f64(),
        digest(&fit).unwrap()
    );
}

#[test]
fn multi_family_replay_is_bit_identical() {
    prove_replay(false);
}

#[test]
fn control_recipe_replay_is_bit_identical() {
    prove_replay(true);
}

#[expect(clippy::disallowed_methods, reason = "native replay file assertions")]
fn prove_replay(controlled: bool) {
    if std::env::var_os("LOOKLAB_REPLAY_PROOF_CHILD").is_some() {
        run_originals(controlled);
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let test = std::thread::current();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test.name().unwrap(), "--nocapture"])
        .env(CAPTURE_DIR, directory.path())
        .env("LOOKLAB_REPLAY_PROOF_CHILD", "1")
        .env_remove("LOOKLAB_CAMPAIGN_ENDPOINT_DIR")
        .status()
        .unwrap();
    assert!(status.success());
    let mut paths: Vec<_> = directory
        .path()
        .read_dir()
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "cbor")
        })
        .collect();
    paths.sort_unstable();
    let mut phases = Vec::new();
    for path in paths {
        let bytes = std::fs::read(&path).unwrap();
        let snapshot = decode(bytes.as_slice()).unwrap();
        let mut round_tripped = Vec::new();
        encode(&snapshot, &mut round_tripped).unwrap();
        assert!(
            bytes == round_tripped,
            "lossy round trip: {}",
            path.display()
        );

        let baseline = std::fs::read_to_string(
            path.with_file_name(path.file_stem().unwrap())
                .with_extension("sha256"),
        )
        .unwrap();
        for threads in [1, 2, 8] {
            let report =
                replay(&path, FitThreads::new(NonZeroUsize::new(threads).unwrap())).unwrap();
            if threads == 1 {
                phases.push(report.phase);
            }
            assert_eq!(
                report.digest.to_string(),
                baseline.trim(),
                "{} at {threads} threads",
                path.display()
            );
            println!(
                "controlled={controlled} capture={} threads={threads} load_seconds={:.6} phase_seconds={:.6} sha256={}",
                path.file_name().unwrap().display(),
                report.load_time.as_secs_f64(),
                report.phase_time.as_secs_f64(),
                report.digest
            );
        }
    }
    assert_eq!(
        phases,
        [
            ReplayPhase::Hierarchical,
            ReplayPhase::PostJoint,
            ReplayPhase::Realizations
        ]
    );
}

#[test]
fn snapshot_codec_preserves_float_bits() {
    let bits = [
        0,
        1,
        0x8000_0000_0000_0000,
        0x3ff0_0000_0000_0001,
        0x7ff0_0000_0000_0000,
        0xfff0_0000_0000_0000,
        0xfff8_0000_0000_0123,
        0x7ff0_0000_0000_0001,
    ];
    let values = bits.map(f64::from_bits);
    let mut bytes = Vec::new();
    encode(&values, &mut bytes).unwrap();
    let decoded: [f64; 8] = ciborium::from_reader(&bytes[MAGIC.len()..]).unwrap();
    assert_eq!(bits, decoded.map(f64::to_bits));
}
