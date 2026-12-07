// SPDX-License-Identifier: AGPL-3.0-or-later

use std::sync::LazyLock;

use looklab_color::Mat3;
use looklab_color::dng::{CalibrationMatrix, DngColorSpec, calibration_temperature};
use looklab_schema::BodyId;
use rawler::imgop::xyz::Illuminant;
use serde::Serialize;

const RAWLER_VERSION: &str = "0.8.0";
static DATABASE: LazyLock<rawler::RawLoader> = LazyLock::new(rawler::RawLoader::new);

#[derive(Serialize)]
struct Profile<'a> {
    format: &'static str,
    version: u32,
    body: &'a BodyId,
    color_matrices: Vec<ColorMatrix>,
}

#[derive(Serialize)]
struct ColorMatrix {
    cct: f64,
    xyz_to_camera: Mat3,
}

/// Only the decoder's base sensor mode supplies a transform.
pub fn rawler_transform(body: &BodyId) -> Result<Option<String>, serde_norway::Error> {
    let (make, model) = (body.make(), body.model());
    let camera = DATABASE
        .get_cameras()
        .values()
        .filter(|camera| {
            camera.mode.is_empty()
                && (camera.clean_make.eq_ignore_ascii_case(make)
                    || camera.make.eq_ignore_ascii_case(make))
                && (camera.clean_model.eq_ignore_ascii_case(model)
                    || camera.model.eq_ignore_ascii_case(model))
        })
        .min_by_key(|camera| (&camera.make, &camera.model));
    let Some(camera) = camera else {
        return Ok(None);
    };
    let color_matrices: Vec<_> = [(Illuminant::A, 17), (Illuminant::D65, 21)]
        .into_iter()
        .filter_map(|(illuminant, code)| {
            let raw = camera.color_matrix.get(&illuminant)?;
            let raw: &[f32; 9] = raw.get(..9)?.try_into().ok()?;
            let rows =
                core::array::from_fn(|r| core::array::from_fn(|c| f64::from(raw[r * 3 + c])));
            Some(ColorMatrix {
                cct: calibration_temperature(code)?,
                xyz_to_camera: Mat3(rows),
            })
        })
        .collect();
    let Ok(spec) = DngColorSpec::new(
        color_matrices
            .iter()
            .filter_map(|entry| CalibrationMatrix::new(entry.cct, entry.xyz_to_camera))
            .collect(),
        Vec::new(),
    ) else {
        return Ok(None);
    };
    if color_matrices
        .iter()
        .any(|entry| spec.camera_to_xyz_d65(entry.cct).is_err())
    {
        return Ok(None);
    }
    let yaml = serde_norway::to_string(&Profile {
        format: "looklab-transform/1",
        version: 1,
        body,
        color_matrices,
    })?;
    Ok(Some(format!(
        "# Source: rawler {RAWLER_VERSION} camera database ({} {})\n{yaml}",
        camera.make, camera.model
    )))
}
