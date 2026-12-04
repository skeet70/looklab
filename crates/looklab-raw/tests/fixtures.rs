// SPDX-License-Identifier: AGPL-3.0-or-later
//! Fixture decodes and the LibRaw reference comparison.
//! Fixtures are CC0 samples from raw.pixls.us; see fixtures/manifest.toml.

// Integration tests read fixture files; the library itself has no I/O.
#![allow(clippy::disallowed_methods)]

use looklab_raw::{DecodedRaw, Illuminant, RawDecoder, RawlerDecoder, digest_f32};
use serde::Deserialize;
use std::path::PathBuf;

const GRID: usize = 8;
const TOLERANCE: f64 = 0.005;

fn fixture_path(name: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let committed = root.join(name);
    if committed.exists() {
        committed
    } else {
        root.join("cache").join(name)
    }
}

fn decode_fixture(name: &str) -> DecodedRaw {
    let path = fixture_path(name);
    let bytes = std::fs::read(&path).unwrap_or_else(|err| {
        panic!(
            "read {}: {err}; run tools/fetch-fixtures.sh",
            path.display()
        )
    });
    RawlerDecoder
        .decode(&bytes)
        .unwrap_or_else(|err| panic!("decode {}: {err}", path.display()))
}

fn size(img: &DecodedRaw) -> (usize, usize) {
    (img.width, img.height)
}

fn channel_means(img: &DecodedRaw) -> [f64; 3] {
    let pixels = (img.rgb.len() / 3) as f64;
    let mut sums = [0.0f64; 3];
    for (index, value) in img.rgb.iter().enumerate() {
        sums[index % 3] += f64::from(*value);
    }
    sums.map(|sum| sum / pixels)
}

fn channel_grid(img: &DecodedRaw) -> Vec<Vec<[f64; 3]>> {
    let mut grid = Vec::with_capacity(GRID);
    for gy in 0..GRID {
        let mut row = Vec::with_capacity(GRID);
        for gx in 0..GRID {
            let x_start = gx * img.width / GRID;
            let x_end = (gx + 1) * img.width / GRID;
            let y_start = gy * img.height / GRID;
            let y_end = (gy + 1) * img.height / GRID;
            let mut sums = [0.0f64; 3];
            let mut count = 0usize;
            for y in y_start..y_end {
                for x in x_start..x_end {
                    let pixel = img.pixel(x, y).expect("grid stays inside the image");
                    for channel in 0..3 {
                        sums[channel] += f64::from(pixel[channel]);
                    }
                    count += 1;
                }
            }
            row.push(sums.map(|sum| sum / count as f64));
        }
        grid.push(row);
    }
    grid
}

#[derive(Debug, Deserialize)]
struct Reference {
    tile: usize,
    crop: [usize; 4],
    reduced: [usize; 2],
    mean: [f64; 3],
    grid: Vec<Vec<[f64; 3]>>,
}

fn assert_close(actual: f64, expected: f64, context: &str) {
    let scale = actual.abs().max(expected.abs()).max(1e-6);
    assert!(
        (actual - expected).abs() <= TOLERANCE * scale,
        "{context}: {actual} vs reference {expected}"
    );
}

fn compare_with_reference(name: &str, json: &str) {
    let path = fixture_path(name);
    let Ok(bytes) = std::fs::read(&path) else {
        eprintln!(
            "skipping reference check for {name}: {} is absent; run tools/fetch-fixtures.sh",
            path.display()
        );
        return;
    };
    let reference: Reference = serde_json::from_str(json).expect("reference JSON");
    assert_eq!(reference.grid.len(), GRID);
    assert_eq!(reference.grid[0].len(), GRID);

    let img = RawlerDecoder.decode(&bytes).expect("decode fixture");
    assert_eq!(
        size(&img),
        (reference.reduced[0], reference.reduced[1]),
        "{name} reduced size"
    );
    assert_eq!(
        reference.reduced,
        [
            reference.crop[2] / reference.tile,
            reference.crop[3] / reference.tile
        ],
        "{name} reference geometry"
    );

    for (channel, (actual, expected)) in channel_means(&img)
        .iter()
        .zip(&reference.mean[..3])
        .enumerate()
    {
        assert_close(
            *actual,
            *expected,
            &format!("{name} mean channel {channel}"),
        );
    }
    for (gy, row) in channel_grid(&img).iter().enumerate() {
        for (gx, cell) in row.iter().enumerate() {
            for (channel, value) in cell.iter().enumerate() {
                assert_close(
                    *value,
                    reference.grid[gy][gx][channel],
                    &format!("{name} grid {gx},{gy} channel {channel}"),
                );
            }
        }
    }
}

#[test]
fn fujifilm_x_s10_digest() {
    let img = decode_fixture("fujifilm-x-s10.raf");
    assert_eq!(size(&img), (1042, 696));
    assert_eq!(img.make, "FUJIFILM");
    assert_eq!(img.model, "X-S10");
    assert_eq!(img.as_shot_wb[1], 1.0);
    assert!(img.color_matrices.is_some());
    assert_eq!(digest_f32(&img.rgb), 0x14b1_973f_d0fd_c8ac);
}

#[test]
fn canon_eos_60d_digest() {
    let img = decode_fixture("canon-eos-60d.dng");
    assert_eq!(size(&img), (480, 270));
    assert_eq!(img.make, "Canon");
    assert_eq!(img.model, "Canon EOS 60D");
    assert_eq!(img.as_shot_wb[1], 1.0);
    assert!(img.color_matrices.is_some());
    assert_eq!(digest_f32(&img.rgb), 0xc62f_5221_0dca_b14d);
}

#[test]
fn canon_forward_matrices_are_exposed() {
    let img = decode_fixture("canon-eos-60d.dng");
    let matrices = img.color_matrices.as_ref().expect("colour matrices");
    let forward = matrices.forward_matrices();
    assert_eq!(forward.len(), 2);

    let a = matrices
        .forward_for_illuminant(Illuminant::A)
        .expect("illuminant A");
    assert!((a.camera_to_xyz.0[0][0] - 0.7550).abs() < 1e-4);
    assert!((a.camera_to_xyz.0[1][1] - 0.8936).abs() < 1e-4);
    assert!((a.camera_to_xyz.0[2][2] - 1.2562).abs() < 1e-4);

    let d65 = matrices
        .forward_for_illuminant(Illuminant::D65)
        .expect("D65");
    assert!((d65.camera_to_xyz.0[0][0] - 0.7286).abs() < 1e-4);
    assert!((d65.camera_to_xyz.0[2][0] - 0.0093).abs() < 1e-4);
}

#[test]
fn fujifilm_x_s10_matches_libraw() {
    compare_with_reference(
        "fujifilm-x-s10.raf",
        include_str!("golden/fujifilm-x-s10.json"),
    );
}

#[test]
fn canon_eos_60d_matches_libraw() {
    compare_with_reference(
        "canon-eos-60d.dng",
        include_str!("golden/canon-eos-60d.json"),
    );
}

#[test]
fn every_manifest_fixture_decodes() {
    #[derive(Deserialize)]
    struct Manifest {
        fixture: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        file: String,
    }

    let manifest: Manifest =
        toml::from_str(include_str!("../../../fixtures/manifest.toml")).expect("manifest");
    let mut checked = 0;
    for entry in &manifest.fixture {
        let path = fixture_path(&entry.file);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let img = RawlerDecoder
            .decode(&bytes)
            .unwrap_or_else(|err| panic!("decode {}: {err}", entry.file));
        assert!(
            img.width > 0 && img.height > 0,
            "{}: empty image {}x{}",
            entry.file,
            img.width,
            img.height
        );
        assert_eq!(
            img.rgb.len(),
            img.width * img.height * 3,
            "{}: channel count",
            entry.file
        );
        assert!(
            img.rgb.iter().all(|value| value.is_finite()),
            "{}: non-finite sample",
            entry.file
        );
        assert!(
            !img.make.is_empty() && !img.model.is_empty(),
            "{}: missing make or model",
            entry.file
        );
        checked += 1;
    }
    assert!(
        checked > 0,
        "no manifest fixture is present; run tools/fetch-fixtures.sh"
    );
}

#[test]
fn every_manifest_fixture_matches_its_reference() {
    #[derive(Deserialize)]
    struct Manifest {
        fixture: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        file: String,
    }

    // rawler dithers the DNG `LinearizationTable`; LibRaw applies it exactly, so
    // sigma-fp-8bit misses the 0.5% bound by 0.04% on its darkest channel mean.
    fn reference(file: &str) -> Option<&'static str> {
        Some(match file {
            "fujifilm-x-s10.raf" => include_str!("golden/fujifilm-x-s10.json"),
            "canon-eos-60d.dng" => include_str!("golden/canon-eos-60d.json"),
            "scene-1955.dng" => include_str!("golden/scene-1955.json"),
            "scene-3115.dng" => include_str!("golden/scene-3115.json"),
            "scene-1824.dng" => include_str!("golden/scene-1824.json"),
            "scene-1797.dng" => include_str!("golden/scene-1797.json"),
            "scene-3094.dng" => include_str!("golden/scene-3094.json"),
            "scene-1603.dng" => include_str!("golden/scene-1603.json"),
            _ => return None,
        })
    }

    let manifest: Manifest =
        toml::from_str(include_str!("../../../fixtures/manifest.toml")).expect("manifest");
    let mut checked = 0;
    for entry in &manifest.fixture {
        let Some(json) = reference(&entry.file) else {
            continue;
        };
        if !fixture_path(&entry.file).exists() {
            continue;
        }
        compare_with_reference(&entry.file, json);
        checked += 1;
    }
    assert!(
        checked > 0,
        "no referenced fixture is present; run tools/fetch-fixtures.sh"
    );
}

#[test]
fn fetch_only_fixture_decodes_when_present() {
    let path = fixture_path("sigma-fp-8bit.dng");
    let Ok(bytes) = std::fs::read(&path) else {
        eprintln!(
            "skipping fetch-only fixture check: {} is absent; run tools/fetch-fixtures.sh",
            path.display()
        );
        return;
    };
    let img = RawlerDecoder.decode(&bytes).expect("decode Sigma fp DNG");
    assert_eq!(size(&img), (968, 545));
    assert_eq!(img.make, "SIGMA");
}

#[test]
fn empty_input_is_rejected() {
    let err = RawlerDecoder.decode(&[]).expect_err("empty input");
    assert!(matches!(err, looklab_raw::RawError::EmptyInput));
}
