// SPDX-License-Identifier: AGPL-3.0-or-later
//! Preview LUTs: a 33³ grid over shaped scene-linear Rec.2020, outputting encoded sRGB.

use looklab_color::ucs::Ucs;
use looklab_color::{Rgb, RgbSpace, Xyz};
use looklab_export::{OutputSpace, in_gamut, perceptual_clip, ucs_to_xyz};
use looklab_model::file::{BaseReference, DeclaredEncoding, LutData, OutputEncoding};
use looklab_model::{Composition, CompositionError, Look, LookDocument, Target};

use crate::PublishError;
use crate::scene::{Scene, SceneKind, SceneName};

pub const LUT_SIZE: usize = 33;
/// `LUT_SIZE³` RGB entries of `f32`.
pub const LUT_BYTES: usize = LUT_SIZE * LUT_SIZE * LUT_SIZE * 3 * 4;

/// Scene-linear value the shaper centres on: middle grey.
pub const PREVIEW_PIVOT: f64 = 0.18;
/// Negative extent of the shaper, in stops below the pivot.
pub const PREVIEW_LOW_EV: f64 = 12.0;
/// Positive extent of the shaper, in stops above the pivot.
pub const PREVIEW_HIGH_EV: f64 = 6.0;

/// `0..1` grid coordinate of a scene-linear value in -EV..+EV around the pivot.
pub fn preview_shaper(value: f64) -> f64 {
    if value >= 0.0 {
        let stops = libm::log2(1.0 + value / PREVIEW_PIVOT)
            / libm::log2(1.0 + libm::pow(2.0, PREVIEW_HIGH_EV));
        0.5 + 0.5 * stops.clamp(0.0, 1.0)
    } else {
        let stops = libm::log2(1.0 - value / PREVIEW_PIVOT)
            / libm::log2(1.0 + libm::pow(2.0, PREVIEW_LOW_EV));
        0.5 - 0.5 * stops.clamp(0.0, 1.0)
    }
}

/// Inverse of [`preview_shaper`].
pub fn preview_unshaper(coordinate: f64) -> f64 {
    let coordinate = coordinate.clamp(0.0, 1.0);
    if coordinate >= 0.5 {
        PREVIEW_PIVOT
            * (libm::pow(
                2.0,
                (coordinate - 0.5) * 2.0 * libm::log2(1.0 + libm::pow(2.0, PREVIEW_HIGH_EV)),
            ) - 1.0)
    } else {
        -PREVIEW_PIVOT
            * (libm::pow(
                2.0,
                (0.5 - coordinate) * 2.0 * libm::log2(1.0 + libm::pow(2.0, PREVIEW_LOW_EV)),
            ) - 1.0)
    }
}

/// Encoded-sRGB preview of a published Look with an identity input transform.
pub fn bake_preview_lut(document: &LookDocument) -> Result<Vec<u8>, CompositionError> {
    Ok(match document.target()? {
        Target::Layered(look) => bake_lut(look, |xyz| xyz),
        Target::Composition(composition) => {
            bake_grid(|xyz| composition_encoded(&composition, None, xyz))
        }
    })
}

/// Encoded-sRGB preview of a LUT composed on an explicit baseline, on the [`bake_lut`]
/// grid. Where the baseline or its rendering is unavailable, the neutral baseline
/// renders.
pub fn bake_lut_preview(
    lut: &LutData,
    encoding: &DeclaredEncoding,
    output: OutputEncoding,
    baseline: &BaseReference,
    base_look: Option<&LookDocument>,
) -> Result<Vec<u8>, CompositionError> {
    let (composition, fallback) = match encoding {
        DeclaredEncoding::SceneReferred { .. } => {
            (Composition::new(encoding, output, lut, None)?, None)
        }
        DeclaredEncoding::DisplayReferred { .. } => {
            let neutral =
                Composition::on_baseline(output, lut, &BaseReference::neutral_baseline(), None)?;
            match Composition::on_baseline(output, lut, baseline, base_look) {
                Ok(composition) => (composition, Some(neutral)),
                Err(_) => (neutral, None),
            }
        }
    };
    Ok(bake_grid(|xyz| {
        composition_encoded(&composition, fallback.as_ref(), xyz)
    }))
}

/// An undefined input renders through `fallback`, else contracts toward the neutral
/// of its luminance.
fn composition_encoded(
    composition: &Composition<'_>,
    fallback: Option<&Composition<'_>>,
    xyz: Xyz,
) -> Rgb {
    if let Ok(encoded) = composition.encoded(xyz) {
        return encoded;
    }
    if let Some(encoded) = fallback.and_then(|fallback| fallback.encoded(xyz).ok()) {
        return encoded;
    }
    let linear = RgbSpace::Srgb.xyz_to_rgb_linear(ucs_to_xyz(
        Target::Composition(composition.clone()).eval(xyz),
    ));
    Rgb::new(
        RgbSpace::Srgb.encode(linear.r),
        RgbSpace::Srgb.encode(linear.g),
        RgbSpace::Srgb.encode(linear.b),
    )
}

fn bake_grid(encoded: impl Fn(Xyz) -> Rgb) -> Vec<u8> {
    let mut out = Vec::with_capacity(LUT_BYTES);
    let scale = 1.0 / (LUT_SIZE - 1) as f64;
    for r in 0..LUT_SIZE {
        for g in 0..LUT_SIZE {
            for b in 0..LUT_SIZE {
                let encoded = encoded(RgbSpace::Rec2020.rgb_linear_to_xyz(Rgb::new(
                    preview_unshaper(r as f64 * scale),
                    preview_unshaper(g as f64 * scale),
                    preview_unshaper(b as f64 * scale),
                )));
                for channel in [encoded.r, encoded.g, encoded.b] {
                    out.extend_from_slice(&(channel.clamp(0.0, 1.0) as f32).to_le_bytes());
                }
            }
        }
    }
    out
}

/// Encoded-sRGB output, little-endian `f32`, red slowest.
///
/// Out-of-gamut targets lose chroma at constant `J'` and hue (docs/04 §7).
/// Lightness is bounded by the sRGB neutral range before chroma clipping.
/// The input transform precedes appearance-domain projection.
/// Inputs outside the forward appearance domain contract toward D65 at fixed luminance.
pub fn bake_lut(look: &Look, input: impl Fn(Xyz) -> Xyz) -> Vec<u8> {
    let lightness_ceiling = preview_lightness_ceiling();
    let mut out = Vec::with_capacity(LUT_BYTES);
    let scale = 1.0 / (LUT_SIZE - 1) as f64;
    for r in 0..LUT_SIZE {
        for g in 0..LUT_SIZE {
            for b in 0..LUT_SIZE {
                let xyz = RgbSpace::Rec2020.rgb_linear_to_xyz(Rgb::new(
                    preview_unshaper(r as f64 * scale),
                    preview_unshaper(g as f64 * scale),
                    preview_unshaper(b as f64 * scale),
                ));
                let target = preview_target(look, input(xyz));
                // Extreme grid chromaticities can exceed CAM16's inverse response domain.
                let target = if in_gamut(target, OutputSpace::Srgb) {
                    target
                } else {
                    perceptual_clip(
                        Ucs::new(target.j.clamp(0.0, lightness_ceiling), target.a, target.b),
                        OutputSpace::Srgb,
                    )
                };
                let clipped = look.output_encode(target, RgbSpace::Srgb);
                let output = ucs_to_xyz(clipped);
                let encoded = RgbSpace::Srgb.xyz_to_rgb_encoded(output);
                // Gamut membership admits a 1e-6 boundary tolerance.
                for channel in [encoded.r, encoded.g, encoded.b] {
                    out.extend_from_slice(&(channel.clamp(0.0, 1.0) as f32).to_le_bytes());
                }
            }
        }
    }
    out
}

fn preview_target(look: &Look, input: Xyz) -> Ucs {
    let target = look.eval(input);
    if target.to_array().iter().all(|channel| channel.is_finite()) {
        return target;
    }
    let luminance = input.y.max(0.0);
    let neutral = RgbSpace::Rec2020.rgb_linear_to_xyz(Rgb::new(luminance, luminance, luminance));
    let mut target = look.eval(neutral);
    let mut inside = 0.0;
    let mut outside = 1.0;
    // Negative scene channels can put CAM16's forward log1p outside its domain.
    for _ in 0..32 {
        let middle = 0.5 * (inside + outside);
        let candidate = look.eval(Xyz::new(
            neutral.x + middle * (input.x - neutral.x),
            luminance,
            neutral.z + middle * (input.z - neutral.z),
        ));
        if candidate
            .to_array()
            .iter()
            .all(|channel| channel.is_finite())
        {
            inside = middle;
            target = candidate;
        } else {
            outside = middle;
        }
    }
    target
}

fn preview_lightness_ceiling() -> f64 {
    let mut inside = 0.0;
    let mut outside = 100.0;
    if in_gamut(Ucs::new(outside, 0.0, 0.0), OutputSpace::Srgb) {
        return outside;
    }
    for _ in 0..32 {
        let middle = 0.5 * (inside + outside);
        if in_gamut(Ucs::new(middle, 0.0, 0.0), OutputSpace::Srgb) {
            inside = middle;
        } else {
            outside = middle;
        }
    }
    inside
}

/// A canonical scene with precomputed LUT interpolation corners and weights.
#[derive(Clone, Debug)]
pub struct PreparedScene {
    pub scene: Scene,
    samples: std::sync::Arc<Vec<Sample>>,
}

#[derive(Clone, Copy, Debug)]
struct Sample {
    corners: [u32; 4],
    weights: [f32; 4],
}

impl PreparedScene {
    pub fn new(mut scene: Scene) -> Self {
        let samples = scene.xyz.iter().map(|xyz| sample(*xyz)).collect::<Vec<_>>();
        scene.xyz = Vec::new();
        Self {
            scene,
            samples: std::sync::Arc::new(samples),
        }
    }

    /// Little-endian dimensions followed by four corner indices and four weight bit patterns per pixel.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(8 + self.samples.len() * 32);
        bytes.extend_from_slice(&self.width().to_le_bytes());
        bytes.extend_from_slice(&self.height().to_le_bytes());
        for sample in self.samples.iter() {
            for corner in sample.corners {
                bytes.extend_from_slice(&corner.to_le_bytes());
            }
            for weight in sample.weights {
                bytes.extend_from_slice(&weight.to_le_bytes());
            }
        }
        bytes
    }

    /// # Errors
    /// Rejects malformed lengths, dimensions outside `1..=1600`, invalid LUT corners and invalid weights.
    pub fn from_bytes(name: SceneName, bytes: &[u8]) -> Result<Self, PublishError> {
        let header = bytes.get(..8).ok_or(PublishError::PreparedScene)?;
        let width = u32::from_le_bytes(header[..4].try_into().expect("four-byte width"));
        let height = u32::from_le_bytes(header[4..].try_into().expect("four-byte height"));
        if !(1..=1600).contains(&width) || !(1..=1600).contains(&height) {
            return Err(PublishError::PreparedScene);
        }
        let pixels = width as usize * height as usize;
        if bytes.len() != 8 + pixels * 32 {
            return Err(PublishError::PreparedScene);
        }
        let mut samples = Vec::with_capacity(pixels);
        for pixel in bytes[8..].as_chunks::<32>().0 {
            let words = pixel.as_chunks::<4>().0;
            let corners = std::array::from_fn(|i| u32::from_le_bytes(words[i]));
            let weights = std::array::from_fn(|i| f32::from_le_bytes(words[i + 4]));
            if corners.iter().any(|corner| {
                *corner as usize > LUT_SIZE * LUT_SIZE * LUT_SIZE * 3 - 3 || corner % 3 != 0
            }) || weights
                .iter()
                .any(|weight| !weight.is_finite() || !(0.0..=1.0).contains(weight))
                || (weights.iter().sum::<f32>() - 1.0).abs() > 4.0 * f32::EPSILON
            {
                return Err(PublishError::PreparedScene);
            }
            samples.push(Sample { corners, weights });
        }
        Ok(Self {
            scene: Scene {
                title: name.as_str().replace('-', " "),
                name,
                kind: SceneKind::TestChart,
                credit: None,
                width,
                height,
                xyz: Vec::new(),
            },
            samples: std::sync::Arc::new(samples),
        })
    }

    pub fn width(&self) -> u32 {
        self.scene.width
    }

    pub fn height(&self) -> u32 {
        self.scene.height
    }

    pub fn pixels(&self) -> usize {
        self.samples.len()
    }
}

/// Renders a scene to RGBA8 with a baked LUT.
///
/// # Errors
/// Rejects a LUT whose byte length differs from [`LUT_BYTES`].
pub fn render_preview(lut: &[u8], scene: &PreparedScene) -> Result<Vec<u8>, PublishError> {
    if lut.len() != LUT_BYTES {
        return Err(PublishError::PreviewLut(lut.len()));
    }
    let values = lut
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect::<Vec<_>>();
    let mut out = Vec::with_capacity(scene.samples.len() * 4);
    for sample in scene.samples.iter() {
        let [c0, c1, c2, c3] = sample.corners.map(|corner| corner as usize);
        let [w0, w1, w2, w3] = sample.weights;
        for channel in 0..3 {
            let value = w0 * values[c0 + channel]
                + w1 * values[c1 + channel]
                + w2 * values[c2 + channel]
                + w3 * values[c3 + channel];
            out.push((value.clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
        }
        out.push(255);
    }
    Ok(out)
}

fn sample(xyz: [f32; 3]) -> Sample {
    let linear = RgbSpace::Rec2020.xyz_to_rgb_linear(Xyz::new(
        f64::from(xyz[0]),
        f64::from(xyz[1]),
        f64::from(xyz[2]),
    ));
    let rgb = [
        preview_shaper(linear.r) as f32,
        preview_shaper(linear.g) as f32,
        preview_shaper(linear.b) as f32,
    ];
    let max = (LUT_SIZE - 1) as f32;
    let pos = [rgb[0] * max, rgb[1] * max, rgb[2] * max];
    let low = [
        (pos[0].floor() as usize).min(LUT_SIZE - 1),
        (pos[1].floor() as usize).min(LUT_SIZE - 1),
        (pos[2].floor() as usize).min(LUT_SIZE - 1),
    ];
    let frac = [
        (pos[0] - low[0] as f32).clamp(0.0, 1.0),
        (pos[1] - low[1] as f32).clamp(0.0, 1.0),
        (pos[2] - low[2] as f32).clamp(0.0, 1.0),
    ];
    let step = |r: usize, g: usize, b: usize| (((r * LUT_SIZE + g) * LUT_SIZE + b) * 3) as u32;
    let c000 = step(low[0], low[1], low[2]);
    let c100 = step((low[0] + 1).min(LUT_SIZE - 1), low[1], low[2]);
    let c010 = step(low[0], (low[1] + 1).min(LUT_SIZE - 1), low[2]);
    let c001 = step(low[0], low[1], (low[2] + 1).min(LUT_SIZE - 1));
    let c110 = step(
        (low[0] + 1).min(LUT_SIZE - 1),
        (low[1] + 1).min(LUT_SIZE - 1),
        low[2],
    );
    let c101 = step(
        (low[0] + 1).min(LUT_SIZE - 1),
        low[1],
        (low[2] + 1).min(LUT_SIZE - 1),
    );
    let c011 = step(
        low[0],
        (low[1] + 1).min(LUT_SIZE - 1),
        (low[2] + 1).min(LUT_SIZE - 1),
    );
    let c111 = step(
        (low[0] + 1).min(LUT_SIZE - 1),
        (low[1] + 1).min(LUT_SIZE - 1),
        (low[2] + 1).min(LUT_SIZE - 1),
    );

    let [r, g, b] = frac;
    let (corners, weights) = if r > g {
        if g > b {
            ([c000, c100, c110, c111], [1.0 - r, r - g, g - b, b])
        } else if r > b {
            ([c000, c100, c101, c111], [1.0 - r, r - b, b - g, g])
        } else {
            ([c000, c001, c101, c111], [1.0 - b, b - r, r - g, g])
        }
    } else if b > g {
        ([c000, c001, c011, c111], [1.0 - b, b - g, g - r, r])
    } else if b > r {
        ([c000, c010, c011, c111], [1.0 - g, g - b, b - r, r])
    } else {
        ([c000, c010, c110, c111], [1.0 - g, g - r, r - b, b])
    };
    Sample { corners, weights }
}

#[cfg(test)]
mod tests {
    use looklab_model::Look;
    use looklab_model::file::identity;

    use super::*;
    use crate::scene::SceneName;

    #[test]
    fn prepared_scene_round_trip_preserves_wire_bits_and_rendered_rgba() {
        let scene = Scene::new(
            SceneName::new("codec").expect("name"),
            3,
            2,
            vec![
                [0.0, 0.0, 0.0],
                [0.2, 0.3, 0.1],
                [-1.0, 0.01, 2.0],
                [10.0, 5.0, 3.0],
                [0.001, 0.002, 0.003],
                [1.0, 1.0, 1.0],
            ],
        )
        .expect("scene");
        let prepared = PreparedScene::new(scene);
        let bytes = prepared.to_bytes();
        assert_eq!(&bytes[..8], &[3, 0, 0, 0, 2, 0, 0, 0]);
        assert_eq!(bytes.len(), 8 + 6 * 32);
        let restored = PreparedScene::from_bytes(SceneName::new("restored").expect("name"), &bytes)
            .expect("prepared scene");
        assert_eq!(restored.to_bytes(), bytes);
        assert_eq!(
            (restored.width(), restored.height(), restored.pixels()),
            (3, 2, 6)
        );
        assert_eq!(restored.scene.name.as_str(), "restored");
        let lut = (0..LUT_BYTES / 4)
            .flat_map(|i| ((i % 257) as f32 / 256.0).to_le_bytes())
            .collect::<Vec<_>>();
        assert_eq!(
            render_preview(&lut, &restored).expect("restored render"),
            render_preview(&lut, &prepared).expect("original render"),
        );
    }

    #[test]
    fn prepared_scene_wire_layout_is_little_endian() {
        let mut bytes = vec![1, 0, 0, 0, 1, 0, 0, 0];
        for corner in [0u32, 3, 6, 9] {
            bytes.extend_from_slice(&corner.to_le_bytes());
        }
        for weight in [0.125f32, 0.25, 0.5, 0.125] {
            bytes.extend_from_slice(&weight.to_le_bytes());
        }
        let prepared = PreparedScene::from_bytes(SceneName::new("wire").expect("name"), &bytes)
            .expect("prepared scene");
        assert_eq!(prepared.to_bytes(), bytes);
        let mut lut = vec![0; LUT_BYTES];
        for (node, value) in [0.0f32, 0.25, 0.5, 1.0].into_iter().enumerate() {
            for channel in 0..3 {
                let offset = (node * 3 + channel) * 4;
                lut[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
        }
        assert_eq!(
            render_preview(&lut, &prepared).expect("render"),
            [112, 112, 112, 255]
        );
    }

    #[test]
    fn prepared_scene_rejects_malformed_bytes() {
        let mut valid = vec![1, 0, 0, 0, 1, 0, 0, 0];
        valid.extend_from_slice(&[0; 16]);
        valid.extend_from_slice(&1.0f32.to_le_bytes());
        valid.extend_from_slice(&[0; 12]);
        let rejects = |bytes: &[u8]| {
            assert!(matches!(
                PreparedScene::from_bytes(SceneName::new("bad").expect("name"), bytes),
                Err(PublishError::PreparedScene),
            ));
        };
        for length in 0..valid.len() {
            rejects(&valid[..length]);
        }
        let mut trailing = valid.clone();
        trailing.push(0);
        rejects(&trailing);
        for offset in [0, 4] {
            for dimension in [0u32, 1601, u32::MAX] {
                let mut bytes = valid.clone();
                bytes[offset..offset + 4].copy_from_slice(&dimension.to_le_bytes());
                rejects(&bytes);
            }
        }
        for offset in [8, 12, 16, 20] {
            for corner in [1u32, (LUT_BYTES / 4) as u32, u32::MAX] {
                let mut bytes = valid.clone();
                bytes[offset..offset + 4].copy_from_slice(&corner.to_le_bytes());
                rejects(&bytes);
            }
        }
        for offset in [24, 28, 32, 36] {
            for weight in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.1, 1.1, 0.5] {
                let mut bytes = valid.clone();
                bytes[offset..offset + 4].copy_from_slice(&weight.to_le_bytes());
                rejects(&bytes);
            }
        }
    }

    #[test]
    fn identity_lut_reproduces_srgb() {
        let document = LookDocument::from_look(
            identity("identity", "1.0.0").expect("id"),
            Look::colorimetric(),
        )
        .expect("document");
        let lut = bake_preview_lut(&document).expect("preview");
        assert_eq!(lut.len(), LUT_BYTES);
        let scene = PreparedScene::new(
            Scene::new(
                SceneName::new("patch").expect("name"),
                1,
                1,
                vec![[0.2, 0.2, 0.2]],
            )
            .expect("scene"),
        );
        let rgba = render_preview(&lut, &scene).expect("render");
        assert_eq!(rgba.len(), 4);
        let expected = RgbSpace::Srgb.xyz_to_rgb_encoded(Xyz::new(0.2, 0.2, 0.2));
        assert!((f64::from(rgba[0]) / 255.0 - expected.r).abs() < 0.02);
        assert!((f64::from(rgba[1]) / 255.0 - expected.g).abs() < 0.02);
        assert!((f64::from(rgba[2]) / 255.0 - expected.b).abs() < 0.02);
        assert_eq!(rgba[3], 255);
    }

    #[test]
    fn nontrivial_lut_is_finite_and_bounded_across_the_full_shaped_grid() {
        for lightness_offset in [-300.0, 0.0, 300.0] {
            let mut look = Look::colorimetric();
            look.residual.basis = looklab_model::ResidualBasis::Grid;
            look.tint.a.fill(6.0);
            look.tint.b.fill(-4.0);
            look.color.g.plane.fill(0.2);
            look.color.g.volume.fill(0.2);
            look.color.r.plane.fill(12.0);
            look.color.r.volume.fill(12.0);
            look.color.lambda.plane.fill(lightness_offset);
            look.color.lambda.volume.fill(lightness_offset);
            let document =
                LookDocument::from_look(identity("finite-preview", "1.0.0").expect("id"), look)
                    .expect("document");
            let lut = bake_preview_lut(&document).expect("preview");
            assert_eq!(lut.len(), LUT_BYTES);
            for (index, bytes) in lut.as_chunks::<4>().0.iter().enumerate() {
                let value = f32::from_le_bytes(*bytes);
                assert!(
                    value.is_finite() && (0.0..=1.0).contains(&value),
                    "lightness offset {lightness_offset}, channel {index}: {value}"
                );
            }
            if lightness_offset != 0.0 {
                let scene = PreparedScene::new(
                    Scene::new(
                        SceneName::new("patch").expect("name"),
                        1,
                        1,
                        vec![[0.2, 0.2, 0.2]],
                    )
                    .expect("scene"),
                );
                let rgba = render_preview(&lut, &scene).expect("render");
                for channel in &rgba[..3] {
                    if lightness_offset > 0.0 {
                        assert!(*channel > 240, "{rgba:?}");
                    } else {
                        assert!(*channel < 50, "{rgba:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn shaper_round_trips_and_covers_the_supported_range() {
        for value in [0.0, 0.001, 0.18, 1.0, 5.0, -0.001, -1.0] {
            let back = preview_unshaper(preview_shaper(value));
            assert!(
                (back - value).abs() <= value.abs() * 1.0e-9,
                "{value} -> {back}"
            );
        }
        assert!(preview_shaper(0.18 * 8.0) > preview_shaper(0.18 * 4.0));
        assert!(preview_shaper(-0.18 * 8.0) < preview_shaper(-0.18 * 4.0));
        assert_eq!(preview_shaper(0.0), 0.5);
    }

    #[test]
    fn render_rejects_a_wrong_lut_length() {
        let scene = PreparedScene::new(
            Scene::new(
                SceneName::new("patch").expect("name"),
                1,
                1,
                vec![[0.2, 0.2, 0.2]],
            )
            .expect("scene"),
        );
        assert!(matches!(
            render_preview(&[0; 4], &scene),
            Err(PublishError::PreviewLut(4))
        ));
    }
}
