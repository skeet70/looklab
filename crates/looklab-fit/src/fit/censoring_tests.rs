// SPDX-License-Identifier: AGPL-3.0-or-later
//! A camera that crushes deep shadows and clips highlights in its 8-bit output.

use super::*;
use crate::observation::{ChannelBound, channel_bounds};
use crate::problem::space_of;
use looklab_color::RgbSpace;
use looklab_samples::SampleSet;

const SEED: u64 = 0x5eed_c0de;
const CLIP_K: f64 = 0.03;
/// Codes at or below this value are written as code 0.
const CRUSH_CODE: f64 = 8.0;
/// Codes at or above this value are written as code 255.
const CLIP_CODE: f64 = 250.0;
const CRUSHED_NEUTRALS: usize = 24;

fn camera_code(value: f32, space: RgbSpace) -> f32 {
    let code = (space.encode(f64::from(value).clamp(0.0, 1.0)) * 255.0).round();
    let code = if code <= CRUSH_CODE {
        0.0
    } else if code >= CLIP_CODE {
        255.0
    } else {
        code
    };
    space.decode(code / 255.0) as f32
}

fn fixture() -> (Vec<FitImage>, FitOptions) {
    let data = crate::synth::dataset(&crate::synth::SynthConfig {
        seed: SEED,
        images: 4,
        samples_per_image: 240,
        noise_ucs: 0.5,
        clip_k: CLIP_K,
        ..crate::synth::SynthConfig::default()
    });
    let images = data
        .images
        .iter()
        .map(|image| {
            let space = space_of(image.samples.header().output_space);
            let mut header = image.samples.header().clone();
            let mut in_rgb = image.samples.in_rgb().to_vec();
            let mut out_rgb: Vec<[f32; 3]> = image
                .samples
                .out_rgb()
                .iter()
                .map(|rgb| rgb.map(|value| camera_code(value, space)))
                .collect();
            let mut density = image.samples.density_w().to_vec();
            let mut flags = image.samples.flags().to_vec();
            for index in 0..CRUSHED_NEUTRALS {
                let level = 2.0e-4 * (1.0 + index as f32 / CRUSHED_NEUTRALS as f32);
                in_rgb.push([level, level * 1.04, level * 1.04]);
                out_rgb.push([0.0; 3]);
                density.push(1.0);
                flags.push(looklab_samples::SampleFlags::NONE);
            }
            header.n = in_rgb.len() as u32;
            let mut image = image.clone();
            image.samples = SampleSet::new(header, in_rgb, out_rgb, density, flags)
                .expect("fixture samples")
                .into();
            image
        })
        .collect();
    let options = FitOptions {
        seed: SEED,
        run_gcv: false,
        ..FitOptions::default()
    };
    (images, options)
}

#[test]
fn crushed_and_clipped_outputs_certify_and_stay_unidentified() {
    let (images, options) = fixture();
    let mut black = 0usize;
    let mut chromatic_floor = 0usize;
    let mut ceiling = 0usize;
    for image in &images {
        let space = space_of(image.samples.header().output_space);
        for rgb in image.samples.out_rgb() {
            let bounds = channel_bounds(*rgb, space);
            let floors = bounds
                .iter()
                .filter(|bound| **bound == Some(ChannelBound::Floor))
                .count();
            black += usize::from(floors == 3);
            chromatic_floor += usize::from(floors == 1);
            ceiling += usize::from(bounds.contains(&Some(ChannelBound::Ceiling)));
        }
    }
    assert!(black >= CRUSHED_NEUTRALS, "{black} crushed neutrals");
    assert!(
        chromatic_floor > 0,
        "no saturated colour with one channel at the floor"
    );
    assert!(ceiling > 0, "no channel at the ceiling");

    let result = crate::fit(&images, &options).expect("fit");
    let report = result
        .diagnostics
        .stationarity
        .expect("the fit reports a certificate");
    assert!(
        report.certificate.is_certified_stationary(),
        "certificate {:?}",
        report.certificate
    );

    let channels = |probe: &crate::types::ProbeEstimate| {
        crate::predict::output_channels(probe.ucs, result.output_space)
    };
    let beyond_a_bound: Vec<_> = result
        .probes
        .probes
        .iter()
        .filter(|probe| {
            channels(probe)
                .iter()
                .any(|value| *value <= 0.0 || *value >= 1.0)
        })
        .collect();
    assert!(
        !beyond_a_bound.is_empty(),
        "no probe beyond an encoding bound"
    );
    for probe in &beyond_a_bound {
        assert!(
            !probe.pre_clip_reliable,
            "probe {} reports identified",
            probe.id_hint
        );
    }
    let censored_only: Vec<_> = beyond_a_bound
        .iter()
        .filter(|probe| {
            let channels = channels(probe);
            channels.iter().all(|value| *value <= 0.0) || channels.iter().all(|value| *value >= 1.0)
        })
        .collect();
    assert!(
        !censored_only.is_empty(),
        "no probe beyond a bound in every channel"
    );
    for probe in censored_only {
        assert!(
            !probe.supported,
            "probe {} reports supported",
            probe.id_hint
        );
    }
}
