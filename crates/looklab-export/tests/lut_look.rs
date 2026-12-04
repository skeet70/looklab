// SPDX-License-Identifier: AGPL-3.0-or-later

use looklab_color::ucs::Ucs;
use looklab_color::{Rgb, RgbSpace};
use looklab_export::card::{CardError, CardMeta, CardOptions, read_card, write_card};
use looklab_export::{
    CubeFile, ExplanationOptions, Lut3d, LutLookError, LutLookOptions, RenderableAppearance,
    checked_appearance, definition_delta, explain_lut_look, import_lut_look, lut_data_from_cube,
    read_cube, ucs_to_xyz, write_cube,
};
use looklab_match::{
    Emphasis, MatchError, OutputPin, PreparedTarget, TargetAppearance, TargetSpec,
};
use looklab_model::basis::{TONE_COEFS, ToneBasis};
use looklab_model::file::{
    BaseField, BaseReference, BaseStatus, DeclaredEncoding, Gamut, LicenseRecord, LogTransfer,
    LookVersion, LutData, LutDefinition, LutRecord, OutputEncoding, Slug,
};
use looklab_model::{
    ClipFunction, ClipSettings, Composition, Density, Look, LookDocument, LookIdentity, LookKind,
    ProbeCovariance, ProbeId, ProbeScalars, Tone, UncertaintyData, WbPolicy, neutral_j_prime,
    probes,
};

fn identity(slug: &str) -> LookIdentity {
    LookIdentity::new(slug, "1.0.0", LookKind::LutDefined, WbPolicy::Adaptive).expect("identity")
}

fn cube() -> CubeFile {
    let mut data = Vec::new();
    for b in 0..3 {
        for g in 0..3 {
            for r in 0..3 {
                let [r, g, b] = [r as f32 / 2.0, g as f32 / 2.0, b as f32 / 2.0];
                data.push([
                    0.85 * r + 0.10 * g + 0.03 * b,
                    0.05 * r + 0.80 * g + 0.10 * b,
                    0.02 * r + 0.08 * g + 0.75 * b,
                ]);
            }
        }
    }
    CubeFile {
        lut: Lut3d {
            size: 3,
            data,
            shaper: None,
        },
        domain: [0.0, 1.0],
    }
}

fn license() -> LicenseRecord {
    LicenseRecord {
        own_work: false,
        source_license: Some("CC0-1.0".to_string()),
        source_url: None,
        attribution: "a donor".to_string(),
    }
}

fn definition() -> LutDefinition {
    LutDefinition {
        name: "Test Look".to_string(),
        license: license(),
        encoding: DeclaredEncoding::SceneReferred {
            transfer: LogTransfer::Flog2,
            gamut: Gamut::Fgamut,
        },
        declared_base: None,
        output: OutputEncoding::Srgb,
        lut: LutRecord {
            size: 3,
            domain_min: [0.0; 3],
            domain_max: [1.0; 3],
            values_ref: looklab_model::BinRef::new("bin:lut").expect("ref"),
        },
        emulates: None,
        superseded_by: None,
        notes: Vec::new(),
    }
}

fn import(cube: &CubeFile, slug: &str, definition: LutDefinition) -> LookDocument {
    import_lut_look(
        identity(slug),
        definition,
        cube,
        None,
        LutLookOptions::default(),
    )
    .expect("import")
    .document
}

fn decoded(document: &LookDocument) -> LookDocument {
    LookDocument::decode(&document.encode().expect("encode")).expect("decode")
}

fn supported_probes(document: &LookDocument) -> Vec<usize> {
    document
        .uncertainty
        .support
        .as_ref()
        .expect("support")
        .values
        .iter()
        .enumerate()
        .filter_map(|(index, value)| (*value > 0.5).then_some(index))
        .collect()
}

fn appearance_at_probes(
    target: impl Fn(looklab_color::Xyz) -> Option<Ucs>,
) -> Vec<Option<[f64; 3]>> {
    probes::v1()
        .probes
        .iter()
        .map(|probe| target(probe.xyz).map(Ucs::to_array))
        .collect()
}

#[test]
fn import_is_deterministic_and_round_trips() {
    let cube = cube();
    let first = import_lut_look(
        identity("test-look"),
        definition(),
        &cube,
        None,
        LutLookOptions::default(),
    )
    .expect("import");
    let second = import_lut_look(
        identity("test-look"),
        definition(),
        &cube,
        None,
        LutLookOptions::default(),
    )
    .expect("import");
    let bytes = first.document.encode().expect("encode");
    assert_eq!(bytes, second.document.encode().expect("encode"));
    let decoded = LookDocument::decode(&bytes).expect("decode");
    assert!(decoded.layers.is_none());
    assert_eq!(decoded.lut, first.document.lut);
    assert_eq!(decoded.encode().expect("re-encode"), bytes);
    assert!(first.supported > 0);
    assert_eq!(first.supported, supported_probes(&decoded).len());
}

#[test]
fn a_display_base_is_pending_until_pinned() {
    let cube = cube();
    let mut pending = definition();
    pending.encoding = DeclaredEncoding::DisplayReferred {
        base: BaseReference::neutral_baseline(),
        status: BaseStatus::BaseIncomplete {
            missing: BaseField::FilmSimulation,
        },
    };
    let imported = import(&cube, "pending-look", pending);
    assert!(!imported.is_matchable());
    assert!(matches!(
        write_card(
            &imported,
            &CardMeta::new("Test", "Test"),
            &CardOptions::default()
        ),
        Err(CardError::NotMatchable(
            looklab_model::MatchRefusal::DisplayBaseUnpinned
        ))
    ));

    let mut pinned = definition();
    pinned.encoding = DeclaredEncoding::DisplayReferred {
        base: BaseReference::neutral_baseline(),
        status: BaseStatus::Pinned,
    };
    let imported = import(&cube, "pinned-look", pinned);
    assert!(imported.is_matchable());
    assert!(
        write_card(
            &imported,
            &CardMeta::new("Test", "Test"),
            &CardOptions::default()
        )
        .is_ok()
    );
}

#[test]
fn definition_delta_of_a_look_with_itself_is_zero() {
    let imported = import(&cube(), "same-look", definition());
    let delta = definition_delta(&imported, None, &imported, None).expect("delta");
    assert_eq!(delta.max, 0.0);
    assert_eq!(delta.p95, 0.0);
    assert!(delta.probes > 0);
}

#[test]
fn a_stored_lut_with_a_non_finite_value_is_rejected() {
    let mut data = cube();
    data.lut.data[0][0] = f32::NAN;
    let values: Vec<f64> = data
        .lut
        .data
        .iter()
        .flat_map(|rgb| rgb.iter().map(|value| *value as f64))
        .collect();
    let _ = LutData::new(3, [0.0; 3], [1.0; 3], values).expect_err("non-finite LUT");
}

#[test]
fn a_cube_that_does_not_match_its_definition_is_rejected() {
    let error = import_lut_look(
        identity("mismatched-grid"),
        definition(),
        &steep_cube(),
        None,
        LutLookOptions::default(),
    )
    .expect_err("grid mismatch");
    assert!(matches!(error, LutLookError::Cube(_)));
}

#[test]
fn a_feasible_published_render_is_checked_and_an_infeasible_one_is_rejected() {
    let probe = probes::v1().probes[0].xyz;
    let look = Look::colorimetric_spline().expect("look");
    let checked = checked_appearance(&look, probe).expect("feasible published render");
    assert!(matches!(
        checked,
        RenderableAppearance::Interior(inverse) if inverse.minimum_margin > 0.0
    ));

    let mut shifted = Look::colorimetric_spline().expect("look");
    shifted.color.lambda.plane.fill(400.0);
    let error = checked_appearance(&shifted, probe).expect_err("infeasible published render");
    assert!(matches!(
        error.kind,
        looklab_model::domain_penalty::DomainViolationKind::Lightness { .. }
    ));
}

#[test]
fn neutral_black_is_a_rendering_boundary_without_an_interior_certificate() {
    let black = RenderableAppearance::try_from(Ucs::new(0.0, 0.0, 0.0))
        .expect("neutral-black rendering boundary");
    assert!(matches!(black, RenderableAppearance::NeutralBlack));
    for invalid in [
        Ucs::new(-1.0, 0.0, 0.0),
        Ucs::new(0.0, 1.0, 0.0),
        Ucs::new(0.0, 0.0, 1.0),
    ] {
        assert!(matches!(
            RenderableAppearance::try_from(invalid)
                .expect_err("invalid nonblack appearance")
                .kind,
            looklab_model::domain_penalty::DomainViolationKind::Lightness { .. }
        ));
    }
}

#[test]
fn a_base_with_an_infeasible_published_render_is_a_domain_violation() {
    let cube = cube();
    let definition = measured_definition(&cube);
    let lut = lut_data_from_cube(&cube).expect("lut");
    let mut look = Look::colorimetric_spline().expect("look");
    look.color.lambda.volume.fill(400.0);
    let probe = probes::v1()
        .probes
        .iter()
        .map(|probe| probe.xyz)
        .find(|xyz| checked_appearance(&look, *xyz).is_err())
        .expect("a probe the shifted base cannot render");
    let feasible =
        LookDocument::from_look(base_identity(), Look::colorimetric_spline().expect("look"))
            .expect("base");
    Composition::new(
        &definition.encoding,
        definition.output,
        &lut,
        Some(&feasible),
    )
    .expect("composition")
    .appearance(probe)
    .expect("feasible base");

    let infeasible = LookDocument::from_look(base_identity(), look).expect("base");
    Composition::new(
        &definition.encoding,
        definition.output,
        &lut,
        Some(&infeasible),
    )
    .expect("composition")
    .appearance(probe)
    .expect_err("infeasible base");
}

#[test]
fn a_layer_less_lut_target_matches_and_renders_a_card() {
    let cube = steep_cube();
    let document = decoded(&import(&cube, "layer-less", scene_definition(&cube)));
    assert!(document.layers.is_none());
    assert!(document.is_matchable());
    let target = document.target().expect("target");
    let probe_set = probes::v1();
    let prepared = PreparedTarget::new(TargetSpec {
        probes: &probe_set,
        function: &target,
        appearance: TargetAppearance::Rendered(
            OutputPin::from_document(&document).expect("output"),
        ),
        uncertainty: Some(&document.uncertainty),
        emphasis: Emphasis::Balanced,
        tau: 1.0,
        support_sigma: 1.5,
        density_floor: Some(0.01),
    })
    .expect("prepared target");
    let supported = supported_probes(&document);
    assert_eq!(prepared.supported, supported);
    for index in &supported {
        let expected = target
            .appearance(probe_set.probes[*index].xyz)
            .expect("supported probe renders");
        assert_eq!(prepared.target[*index].to_array(), expected.to_array());
    }

    let bytes = write_card(
        &document,
        &CardMeta::new("Test", "Test"),
        &CardOptions::default(),
    )
    .expect("card");
    let card = read_card(&bytes).expect("read card");
    assert_eq!(card.fit().len(), probe_set.probes.len());
    assert!(
        card.fit()
            .iter()
            .all(|record| record.output.iter().all(|value| value.is_finite()))
    );
    assert!(decoded(&document).layers.is_none());
}

#[test]
fn explaining_an_import_reports_its_approximation_and_leaves_the_import_unchanged() {
    let cube = cube();
    let document = import(&cube, "explained", definition());
    assert!(document.is_matchable());
    let before = document.encode().expect("encode");
    let explanation =
        explain_lut_look(&document, ExplanationOptions::default()).expect("explanation");
    assert!(explanation.approximation.probes > 0);
    assert!(explanation.approximation.p95.is_finite());
    assert!(!explanation.by_group.is_empty());
    LookDocument::from_look(base_identity(), explanation.look).expect("storable explanation");
    assert_eq!(document.encode().expect("encode"), before);
}

fn bt709_decode(code: f64) -> f64 {
    if code < 0.081 {
        code / 4.5
    } else {
        libm::pow((code + 0.099) / 1.099, 1.0 / 0.45)
    }
}

fn layered_look() -> Look {
    let mut look = Look::colorimetric_spline().expect("tone spline");
    if let Tone::Spline { c0, beta } = &mut look.tone {
        *c0 *= 1.06;
        for coefficient in beta.iter_mut() {
            *coefficient *= 1.03;
        }
    }
    look.tint.a.fill(0.5);
    look.tint.b.fill(-0.3);
    look.color.g.plane.fill(0.02);
    look.color.r.plane.fill(0.5);
    look.color.lambda.volume.fill(0.15);
    look.clip = ClipSettings {
        function: ClipFunction::TanhSoftV1,
        k: 0.005,
    };
    look
}

fn synthetic_cube(look: &Look) -> CubeFile {
    const SIZE: usize = 33;
    let mut data = Vec::with_capacity(SIZE * SIZE * SIZE);
    for b in 0..SIZE {
        for g in 0..SIZE {
            for r in 0..SIZE {
                let code = [r, g, b].map(|index| index as f64 / (SIZE - 1) as f64);
                let linear = Rgb::new(
                    bt709_decode(code[0]),
                    bt709_decode(code[1]),
                    bt709_decode(code[2]),
                );
                let xyz = RgbSpace::Srgb.rgb_linear_to_xyz(linear);
                let post = look.output_encode(look.eval(xyz), RgbSpace::Srgb);
                let srgb = RgbSpace::Srgb.xyz_to_rgb_linear(ucs_to_xyz(post));
                data.push([
                    RgbSpace::Srgb.encode(srgb.r) as f32,
                    RgbSpace::Srgb.encode(srgb.g) as f32,
                    RgbSpace::Srgb.encode(srgb.b) as f32,
                ]);
            }
        }
    }
    CubeFile {
        lut: Lut3d {
            size: SIZE as u32,
            data,
            shaper: None,
        },
        domain: [0.0, 1.0],
    }
}

fn synthetic_definition(cube: &CubeFile) -> LutDefinition {
    let lut = lut_data_from_cube(cube).expect("lut");
    LutDefinition {
        name: "Synthetic".to_string(),
        license: license(),
        encoding: DeclaredEncoding::DisplayReferred {
            base: BaseReference::neutral_baseline(),
            status: BaseStatus::Pinned,
        },
        declared_base: None,
        output: OutputEncoding::Srgb,
        lut: lut.record(),
        emulates: None,
        superseded_by: None,
        notes: Vec::new(),
    }
}

fn lowered_white_look() -> Look {
    const PLATEAU_Y: f64 = 0.793_361_860_471;
    let s_plateau = libm::log2(PLATEAU_Y / 0.18);
    let basis = ToneBasis::new();
    let mut normal = [[0.0_f64; TONE_COEFS + 1]; TONE_COEFS + 1];
    let mut rhs = [0.0_f64; TONE_COEFS + 1];
    for step in 0..=240 {
        let s = -10.0 + 15.5 * step as f64 / 240.0;
        let value = neutral_j_prime(0.18 * libm::pow(2.0, s.min(s_plateau)));
        let mut row = [1.0_f64; TONE_COEFS + 1];
        row[1..].copy_from_slice(&basis.values(s));
        for (a, row_a) in row.iter().enumerate() {
            rhs[a] += row_a * value;
            for (b, row_b) in row.iter().enumerate() {
                normal[a][b] += row_a * row_b;
            }
        }
    }
    let mut look = Look::colorimetric();
    look.tone = monotone_tone(&normal, &rhs).expect("monotone tone");
    look
}

/// Active-set least squares for `c0 + Σ β_k I_k` with `β ≥ 0`.
fn monotone_tone(
    normal: &[[f64; TONE_COEFS + 1]; TONE_COEFS + 1],
    rhs: &[f64; TONE_COEFS + 1],
) -> Option<Tone> {
    let mut active = [true; TONE_COEFS];
    loop {
        let index: Vec<usize> = (0..TONE_COEFS).filter(|k| active[*k]).collect();
        let variables: Vec<usize> = std::iter::once(0)
            .chain(index.iter().map(|k| k + 1))
            .collect();
        let mut system = [[0.0_f64; TONE_COEFS + 2]; TONE_COEFS + 1];
        for (a, variable_a) in variables.iter().enumerate() {
            for (b, variable_b) in variables.iter().enumerate() {
                system[a][b] = normal[*variable_a][*variable_b];
            }
            system[a][a] += 1.0e-12;
            system[a][variables.len()] = rhs[*variable_a];
        }
        let solution = solve_dense(&mut system, variables.len())?;
        let mut worst = None;
        let mut most_negative = 0.0;
        for (slot, coefficient) in index.iter().enumerate() {
            if solution[slot + 1] < most_negative {
                most_negative = solution[slot + 1];
                worst = Some(*coefficient);
            }
        }
        match worst {
            Some(coefficient) => active[coefficient] = false,
            None => {
                let mut beta = [0.0_f64; TONE_COEFS];
                for (slot, coefficient) in index.iter().enumerate() {
                    beta[*coefficient] = solution[slot + 1];
                }
                return Tone::spline(solution[0], beta).ok();
            }
        }
    }
}

fn solve_dense(a: &mut [[f64; TONE_COEFS + 2]; TONE_COEFS + 1], size: usize) -> Option<Vec<f64>> {
    for column in 0..size {
        let pivot = (column + 1..size).fold(column, |best, row| {
            if a[row][column].abs() > a[best][column].abs() {
                row
            } else {
                best
            }
        });
        if a[pivot][column].abs() < 1.0e-18 {
            return None;
        }
        a.swap(column, pivot);
        let diagonal = a[column][column];
        for entry in &mut a[column][column..=size] {
            *entry /= diagonal;
        }
        let pivot_row = a[column][column..=size].to_vec();
        for (row, values) in a.iter_mut().enumerate() {
            if row == column {
                continue;
            }
            let factor = values[column];
            for (entry, pivot_entry) in values[column..=size].iter_mut().zip(&pivot_row) {
                *entry -= factor * pivot_entry;
            }
        }
    }
    Some(a.iter().take(size).map(|row| row[size]).collect())
}

#[test]
fn a_lowered_white_lut_imports() {
    let generated = synthetic_cube(&lowered_white_look());
    let white = generated.lut.data.last().expect("white node");
    assert!(
        (white[0] - 0.8898).abs() < 0.01 && (white[1] - 0.8898).abs() < 0.01,
        "the control LUT must lower white, got {white:?}"
    );
    let text = write_cube(&generated.lut, "lowered-white", [0.0, 1.0]);
    let cube = read_cube(&text).expect("cube");
    let definition = synthetic_definition(&cube);
    let document = decoded(&import(&cube, "lowered-white", definition.clone()));
    assert!(document.is_matchable());
    let lut = lut_data_from_cube(&cube).expect("lut");
    let composition =
        Composition::new(&definition.encoding, definition.output, &lut, None).expect("composition");
    let target = document.target().expect("target");
    assert_eq!(
        appearance_at_probes(|xyz| target.appearance(xyz).ok()),
        appearance_at_probes(|xyz| composition.appearance(xyz).ok())
    );
}

fn probe_index(id: ProbeId) -> usize {
    probes::v1()
        .probes
        .iter()
        .position(|probe| probe.id == id)
        .unwrap_or_else(|| panic!("probe {}", id.as_str()))
}

fn base_identity() -> LookIdentity {
    LookIdentity::new(
        "measured-base",
        "1.0.0",
        LookKind::NativeFamily,
        WbPolicy::Adaptive,
    )
    .expect("base identity")
}

fn measured_base() -> LookDocument {
    let probe_set = probes::v1();
    let count = probe_set.probes.len();
    let uncertain = probe_index(ProbeId::new("gray-s-1.00"));
    let amplified = probe_index(ProbeId::new("gray-s-2.00"));
    let clipped = probe_index(ProbeId::new("gray-s+1.00"));
    let unsupported = probe_index(ProbeId::new("gray-s-3.00"));
    let mut covariance = vec![0.0_f64; count * 9];
    let mut sigma = vec![0.0_f64; count];
    let mut support = vec![1.0_f64; count];
    let mut reliable = vec![1.0_f64; count];
    let mut density = vec![1.0_f64; count];
    for index in 0..count {
        let variance = if index == uncertain { 9.0 } else { 0.0025 };
        covariance[index * 9] = variance;
        covariance[index * 9 + 4] = variance;
        covariance[index * 9 + 8] = variance;
        sigma[index] = (3.0 * variance).sqrt();
    }
    support[unsupported] = 0.0;
    reliable[clipped] = 0.0;
    density[amplified] = 0.42;
    let uncertainty = UncertaintyData {
        probe_cov_post: Some(ProbeCovariance::new(count, covariance).expect("covariance")),
        probe_sigma_post: Some(ProbeScalars::new(sigma).expect("sigma")),
        probe_pre_reliable: Some(ProbeScalars::new(reliable).expect("reliable")),
        support: Some(ProbeScalars::new(support).expect("support")),
        density: Some(Density::new(density).expect("density")),
        ..UncertaintyData::default()
    };
    LookDocument::from_look(base_identity(), layered_look())
        .expect("base document")
        .with_uncertainty(uncertainty)
        .expect("base uncertainty")
}

/// A LUT with slope 1.8 up to quarter code, steeper to mid code, flat above it.
fn steep_cube() -> CubeFile {
    const SIZE: usize = 5;
    let map = |code: f64| {
        if code <= 0.25 {
            1.8 * code
        } else if code <= 0.5 {
            0.45 + 2.2 * (code - 0.25)
        } else {
            1.0
        }
    };
    let mut data = Vec::new();
    for b in 0..SIZE {
        for g in 0..SIZE {
            for r in 0..SIZE {
                let [r, g, b] = [
                    map(r as f64 / (SIZE - 1) as f64),
                    map(g as f64 / (SIZE - 1) as f64),
                    map(b as f64 / (SIZE - 1) as f64),
                ];
                data.push([r as f32, g as f32, b as f32]);
            }
        }
    }
    CubeFile {
        lut: Lut3d {
            size: SIZE as u32,
            data,
            shaper: None,
        },
        domain: [0.0, 1.0],
    }
}

fn measured_definition(cube: &CubeFile) -> LutDefinition {
    let lut = lut_data_from_cube(cube).expect("lut");
    LutDefinition {
        name: "Measured".to_string(),
        license: license(),
        encoding: DeclaredEncoding::DisplayReferred {
            base: BaseReference::Look {
                slug: Slug::new("measured-base").expect("slug"),
                version: LookVersion::new("1.0.0").expect("version"),
            },
            status: BaseStatus::Pinned,
        },
        declared_base: None,
        output: OutputEncoding::Srgb,
        lut: lut.record(),
        emulates: None,
        superseded_by: None,
        notes: Vec::new(),
    }
}

#[test]
fn a_measured_base_inherits_uncertainty_through_the_lut() {
    let base = measured_base();
    let cube = steep_cube();
    let imported = import_lut_look(
        identity("measured-import"),
        measured_definition(&cube),
        &cube,
        Some(&base),
        LutLookOptions::default(),
    )
    .expect("import");
    let decoded = decoded(&imported.document);
    let uncertainty = &decoded.uncertainty;
    let covariance = uncertainty
        .probe_cov_post
        .as_ref()
        .expect("post covariance");
    let sigma = uncertainty.probe_sigma_post.as_ref().expect("post sigma");
    let support = uncertainty.support.as_ref().expect("support");
    let density = uncertainty.density.as_ref().expect("density");

    let uncertain = probe_index(ProbeId::new("gray-s-1.00"));
    let amplified = probe_index(ProbeId::new("gray-s-2.00"));
    let unsupported = probe_index(ProbeId::new("gray-s-3.00"));
    assert_eq!(covariance.probes, probes::v1().probes.len());
    assert_eq!(covariance.values.len(), covariance.probes * 9);
    assert_eq!(support.values[uncertain], 0.0);
    assert_eq!(support.values[unsupported], 0.0);
    assert!(sigma.values[uncertain] > 1.5);
    assert_eq!(density.values[amplified], 0.42);
    let base_sigma = base
        .uncertainty
        .probe_sigma_post
        .as_ref()
        .expect("base sigma");
    assert!(sigma.values[amplified] > base_sigma.values[amplified]);

    let supported = supported_probes(&decoded);
    assert!(!supported.is_empty());
    assert!(supported.len() < support.values.len());
    assert!(decoded.is_matchable());
    let target = decoded.target().expect("target");
    let probe_set = probes::v1();
    let prepared = PreparedTarget::new(TargetSpec {
        probes: &probe_set,
        function: &target,
        appearance: TargetAppearance::Rendered(OutputPin::from_document(&decoded).expect("output")),
        uncertainty: Some(&decoded.uncertainty),
        emphasis: Emphasis::Balanced,
        tau: 1.0,
        support_sigma: 1.5,
        density_floor: Some(0.01),
    })
    .expect("prepared target");
    assert_eq!(prepared.supported, supported);
    assert_eq!(prepared.weight[uncertain], 0.0);
    assert_eq!(prepared.weight[unsupported], 0.0);
    assert!(prepared.weight[supported[0]] > 0.0);
}

#[test]
fn a_measured_base_without_uncertainty_is_not_matchable() {
    let base = LookDocument::from_look(base_identity(), layered_look()).expect("base document");
    let cube = cube();
    let imported = import_lut_look(
        identity("missing-base-uncertainty"),
        measured_definition(&cube),
        &cube,
        Some(&base),
        LutLookOptions::default(),
    )
    .expect("import");
    let decoded = decoded(&imported.document);
    let sigma = decoded
        .uncertainty
        .probe_sigma_post
        .as_ref()
        .expect("post sigma");
    assert!(sigma.values.iter().all(|value| *value > 1.5));
    assert!(supported_probes(&decoded).is_empty());
    assert!(!decoded.is_matchable());
    let target = decoded.target().expect("target");
    let probe_set = probes::v1();
    assert!(matches!(
        PreparedTarget::new(TargetSpec {
            probes: &probe_set,
            function: &target,
            appearance: TargetAppearance::Rendered(
                OutputPin::from_document(&decoded).expect("output"),
            ),
            uncertainty: Some(&decoded.uncertainty),
            emphasis: Emphasis::Balanced,
            tau: 1.0,
            support_sigma: 1.5,
            density_floor: Some(0.01),
        }),
        Err(MatchError::NoSupportedProbes)
    ));
}

fn scene_definition(cube: &CubeFile) -> LutDefinition {
    let mut definition = definition();
    definition.lut = lut_data_from_cube(cube).expect("lut").record();
    definition
}

/// A composition without a measured base carries zero covariance wherever it is
/// supported.
fn assert_baseless_uncertainty(document: &LookDocument) {
    let count = probes::v1().probes.len();
    let uncertainty = &document.uncertainty;
    let covariance = uncertainty
        .probe_cov_post
        .as_ref()
        .expect("post covariance");
    let sigma = uncertainty.probe_sigma_post.as_ref().expect("post sigma");
    let density = uncertainty.density.as_ref().expect("density");
    assert_eq!(covariance.probes, count);
    assert_eq!(covariance.values.len(), count * 9);
    assert_eq!(sigma.values.len(), count);
    assert!(
        density
            .values
            .iter()
            .all(|value| value.is_finite() && *value >= 0.0)
    );
    let supported = supported_probes(document);
    assert!(!supported.is_empty());
    assert!(supported.len() < count);
    for index in &supported {
        assert_eq!(sigma.values[*index], 0.0);
        assert!(
            covariance.values[index * 9..index * 9 + 9]
                .iter()
                .all(|value| *value == 0.0)
        );
    }
    assert!(document.is_matchable());
    let target = document.target().expect("target");
    let probe_set = probes::v1();
    let prepared = PreparedTarget::new(TargetSpec {
        probes: &probe_set,
        function: &target,
        appearance: TargetAppearance::Rendered(OutputPin::from_document(document).expect("output")),
        uncertainty: Some(&document.uncertainty),
        emphasis: Emphasis::Balanced,
        tau: 1.0,
        support_sigma: 1.5,
        density_floor: Some(0.01),
    })
    .expect("prepared target");
    assert_eq!(prepared.supported, supported);
    let unsupported = (0..count)
        .find(|index| !supported.contains(index))
        .expect("unsupported probe");
    assert_eq!(prepared.weight[unsupported], 0.0);
    assert!(prepared.weight[supported[0]] > 0.0);

    let bytes = write_card(
        document,
        &CardMeta::new("Test", "Test"),
        &CardOptions::default(),
    )
    .expect("card");
    let card = read_card(&bytes).expect("read card");
    assert_eq!(card.fit().len(), count);
    for (index, record) in card.fit().iter().enumerate() {
        assert_eq!(record.supported, supported.contains(&index));
    }
}

#[test]
fn a_scene_referred_import_has_zero_covariance_where_supported() {
    let cube = steep_cube();
    let document = decoded(&import(&cube, "scene-uncertainty", scene_definition(&cube)));
    assert_baseless_uncertainty(&document);
}

#[test]
fn a_neutral_base_import_has_zero_covariance_where_supported() {
    let cube = steep_cube();
    let document = decoded(&import(
        &cube,
        "neutral-uncertainty",
        synthetic_definition(&cube),
    ));
    assert_baseless_uncertainty(&document);
}
