// SPDX-License-Identifier: AGPL-3.0-or-later

use looklab_color::{Rgb, RgbSpace};
use looklab_export::{CubeFile, Lut3d, LutLookOptions, import_lut_look, lut_data_from_cube};
use looklab_model::file::{
    DeclaredEncoding, Gamut, LicenseRecord, LogTransfer, LutDefinition, OutputEncoding,
};
use looklab_model::{LookIdentity, LookKind, WbPolicy};
use looklab_publish::{
    LUT_BYTES, PreparedScene, Scene, SceneName, bake_preview_lut, render_preview,
};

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

#[test]
fn a_layer_less_lut_look_bakes_a_preview_of_its_composition() {
    let cube = cube();
    let definition = LutDefinition {
        name: "Preview".to_string(),
        license: LicenseRecord {
            own_work: true,
            source_license: None,
            source_url: None,
            attribution: "test".to_string(),
        },
        encoding: DeclaredEncoding::SceneReferred {
            transfer: LogTransfer::Flog2,
            gamut: Gamut::Fgamut,
        },
        declared_base: None,
        output: OutputEncoding::Srgb,
        lut: lut_data_from_cube(&cube).expect("lut").record(),
        emulates: None,
        superseded_by: None,
        notes: Vec::new(),
    };
    let document = import_lut_look(
        LookIdentity::new("preview", "1.0.0", LookKind::LutDefined, WbPolicy::Adaptive)
            .expect("identity"),
        definition,
        &cube,
        None,
        LutLookOptions::default(),
    )
    .expect("import")
    .document;
    assert!(document.layers.is_none());
    let lut = bake_preview_lut(&document).expect("preview");
    assert_eq!(lut.len(), LUT_BYTES);

    let gray = RgbSpace::Rec2020.rgb_linear_to_xyz(Rgb::new(0.18, 0.18, 0.18));
    let scene = PreparedScene::new(
        Scene::new(
            SceneName::new("patch").expect("name"),
            1,
            1,
            vec![[gray.x as f32, gray.y as f32, gray.z as f32]],
        )
        .expect("scene"),
    );
    let rgba = render_preview(&lut, &scene).expect("render");
    let expected = document
        .target()
        .expect("target")
        .encoded(gray)
        .expect("gray renders");
    for (channel, expected) in rgba[..3].iter().zip([expected.r, expected.g, expected.b]) {
        assert!(
            (f64::from(*channel) / 255.0 - expected).abs() < 0.02,
            "{rgba:?} vs {expected}"
        );
    }
}
