// SPDX-License-Identifier: AGPL-3.0-or-later
//! T and N own the neutral axis (docs/02 §3.3, §3.5, §4).

#![cfg(not(target_os = "wasi"))]

use looklab_color::Xyz;
use looklab_model::basis::{TONE_COEFS, residual_weights};
use looklab_model::look::{BlendWeights, NeutralChroma, ResidualWeights};
use looklab_model::solve::reference_white;
use looklab_model::{FormatId, Look, LookDocument, LookInput, ResidualBasis, Tone};
use proptest::prelude::*;

/// The input at `Y = 0.18·2^s` with `n = r = 0` exactly.
fn neutral_input(s: f64) -> LookInput {
    let mut input = LookInput::new(reference_white().scale(0.18 * libm::pow(2.0, s)));
    input.neutral = NeutralChroma { a: 0.0, b: 0.0 };
    input.blend = BlendWeights::new(input.neutral);
    input.residual_a = 0.0;
    input.residual_b = 0.0;
    let (indices, weights) = residual_weights(input.s_lookup, 0.0, 0.0);
    input.residual = ResidualWeights { indices, weights };
    input
}

/// A Look in the fitted parameterization: every coefficient but Λ's `C = 0` plane is free.
fn owned_look(seed: &[f64]) -> Look {
    let mut look = Look::colorimetric();
    let mut beta = [0.0_f64; TONE_COEFS];
    for (k, value) in beta.iter_mut().enumerate() {
        *value = 2.0 + seed[k % seed.len()];
    }
    look.tone = Tone::spline(seed[0] * 4.0, beta).expect("non-negative betas");
    let mut next = seed.iter().copied().cycle();
    for value in look
        .tint
        .a
        .iter_mut()
        .chain(look.tint.b.iter_mut())
        .chain(look.color.g.plane.iter_mut())
        .chain(look.color.g.volume.iter_mut())
        .chain(look.color.r.volume.iter_mut())
        .chain(look.color.lambda.volume.iter_mut())
        .chain(look.color.lambda.core.iter_mut())
    {
        *value = next.next().expect("cycled seed");
    }
    for (index, value) in look.residual.values.iter_mut().enumerate() {
        *value = seed[index % seed.len()] * libm::sin(index as f64);
    }
    look
}

proptest! {
    #[test]
    fn lambda_and_the_residual_vanish_on_the_neutral_axis(
        seed in prop::collection::vec(-1.0_f64..1.0, 7..23),
        s in -14.0_f64..8.0,
    ) {
        let look = owned_look(&seed);
        prop_assert!(look.owns_neutral_axis());
        let values = look.layer_values(&neutral_input(s));
        prop_assert_eq!(values.lambda, 0.0);
        prop_assert_eq!(values.residual, [0.0; 3]);
    }
}

#[test]
fn the_complete_neutral_response_is_t_and_n() {
    let look = owned_look(&[0.3, -0.7, 0.9, 0.1, -0.4]);
    for step in 0..=40 {
        let s = -12.0 + 18.0 * step as f64 / 40.0;
        let values = look.layer_values(&neutral_input(s));
        assert_eq!(values.t + values.lambda + values.residual[0], values.t);
        assert_eq!(values.n_a + values.residual[1], values.n_a);
        assert_eq!(values.n_b + values.residual[2], values.n_b);
    }
}

#[test]
fn lambda_and_the_residual_act_off_the_neutral_axis() {
    let look = owned_look(&[0.3, -0.7, 0.9, 0.1, -0.4]);
    let white = reference_white().scale(0.18);
    let input = LookInput::new(Xyz::new(white.x + 0.004, white.y, white.z - 0.006));
    let values = look.layer_values(&input);
    assert_ne!(values.lambda, 0.0);
    assert!(values.residual.iter().all(|value| *value != 0.0));
}

#[test]
fn a_grid_residual_acts_on_the_neutral_axis() {
    let mut look = owned_look(&[0.3, -0.7, 0.9, 0.1, -0.4]);
    look.residual.basis = ResidualBasis::Grid;
    let values = look.layer_values(&neutral_input(0.0));
    assert!(values.residual.iter().all(|value| *value != 0.0));
}

#[test]
fn the_owned_conversion_drops_lambda_plane_and_tapers_the_grid() {
    let mut legacy = owned_look(&[0.3, -0.7, 0.9, 0.1, -0.4]);
    legacy.color.lambda.plane.fill(2.5);
    legacy.residual.basis = ResidualBasis::Grid;
    assert!(!legacy.owns_neutral_axis());
    let owned = legacy.with_owned_neutral_axis();
    assert!(owned.owns_neutral_axis());
    let values = owned.layer_values(&neutral_input(1.0));
    assert_eq!(values.lambda, 0.0);
    assert_eq!(values.residual, [0.0; 3]);
}

#[test]
fn a_looklab_2_file_keeps_its_grid_residual_and_format() {
    let bytes = include_bytes!("../../../data/card/conformance-v1/valid/look.looklab");
    let document = LookDocument::decode(bytes).expect("decodes");
    assert_eq!(document.file.format, FormatId::LookV2);
    let layers = document.layers.clone().expect("layers");
    assert_eq!(layers.residual.basis, ResidualBasis::Grid);
    let rewritten = LookDocument::from_look(document.file.look.clone(), layers).expect("document");
    assert_eq!(rewritten.file.format, FormatId::LookV2);
}

#[test]
fn an_owned_look_round_trips_as_looklab_3() {
    let look = owned_look(&[0.3, -0.7, 0.9, 0.1, -0.4]);
    let identity = looklab_model::file::identity("owned", "1.0.0").expect("identity");
    let document = LookDocument::from_look(identity, look.clone()).expect("document");
    assert_eq!(document.file.format, FormatId::LookV3);
    let decoded = LookDocument::decode(&document.encode().expect("encodes")).expect("decodes");
    assert_eq!(decoded.layers, Some(look));
}

#[test]
fn a_tapered_residual_with_a_lambda_plane_has_no_format() {
    let mut look = owned_look(&[0.3, -0.7, 0.9, 0.1, -0.4]);
    look.color.lambda.plane[3] = 1.0;
    let identity = looklab_model::file::identity("mixed", "1.0.0").expect("identity");
    assert!(LookDocument::from_look(identity, look).is_err());
}
