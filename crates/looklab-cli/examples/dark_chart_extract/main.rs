// SPDX-License-Identifier: AGPL-3.0-or-later
//! Dark-chart readout extractor: original JPEG codes and undemosaiced RAW statistics per
//! chart patch for the 0 EV, −4 EV, −7 EV and lens-cap frames, written as
//! `looklab-dark-chart-readout/1` JSON for `tools/dark-chart/report.py`.
//!
//! Patch rectangles are set on the 0 EV JPEG and reused for every frame; the RAW frames are
//! registered against each other to check that. JPEG rectangles map to CFA sites through the
//! looklab-prep alignment of the 0 EV pair (`Alignment::jpeg_to_raw`), the reduced-demosaic
//! tile size and rawler's active area. Settings come from `exiftool` (EXIF and the Fujifilm
//! makernote), never from the checklist.
//!
//! Section F scores in-camera re-renders of the 0 EV RAF, one JPEG per film simulation, against
//! three predictors (`colour.rs`); the RENDERS file lists `{"renders": [{"jpeg", "pins"}]}` with
//! paths relative to it. A 0 EV frame shot in Auto WB, labelled `0-auto`, is the other source of
//! section F and half of the WB offset look. The shadow verdict reads neither.
//!
//! A frame on a firmware version the realization does not list, but inside the pinned epoch's
//! declared range, is scored with the reference composition and every prediction is labelled
//! unmeasured. `--firmware-equivalence-basis TEXT` names documentation accepted as rendering
//! equivalence for such versions; the label then says so, and it is still not a measured contrast.
//!
//! Usage: `cargo run -p looklab-cli --example dark_chart_extract -- PATCHES.json OUT.json
//! [--overlay OUT.png] [--pins BUNDLE_DIR [--foreign-pins-dry-run]
//! [--firmware-equivalence-basis TEXT]] [--renders RENDERS.json]`

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use looklab_color::{Mat3, RgbSpace, Xyz};
use looklab_prep::{Alignment, DecodedJpeg, PrepParams, decode_jpeg, prepare_aligned_raw};
use looklab_raw::{DecodedRaw, Illuminant, Orientation, RawDecoder, RawlerDecoder};
use looklab_samples::OutputSpace;
use rawler::RawImageData;
use rawler::decoders::RawDecodeParams;
use rawler::rawimage::{RawImage, RawPhotometricInterpretation};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

mod colour;
mod pins;

const SCHEMA: &str = "looklab-dark-chart-readout/1";
const MIN_INNER: u32 = 64;
const REGISTRATION_SEARCH: i64 = 4;
const REGISTRATION_MIN_CORRELATION: f64 = 0.5;
/// D65 white, CIE 1931 2° observer, Y = 1.
const D65: [f64; 3] = [0.950_47, 1.0, 1.088_83];
const LUMA_Y: usize = 1;
/// The 0 EV frame shot in Auto WB: section F's colour frame and half of the WB offset look.
const AUTO_FRAME: &str = "0-auto";
/// Settings rows the X-M1 has no control or tag for.
const X_M1_ABSENT: [&str; 6] = [
    "D-range priority",
    "clarity",
    "color chrome effect",
    "color chrome FX blue",
    "grain",
    "smooth skin",
];

#[derive(Deserialize)]
struct PatchFile {
    frames: Vec<FrameSpec>,
    mid_grey: String,
    patches: Vec<PatchSpec>,
}

#[derive(Deserialize)]
struct FrameSpec {
    label: String,
    raw: PathBuf,
    jpeg: PathBuf,
}

#[derive(Deserialize)]
struct RenderFile {
    renders: Vec<RenderSpec>,
}

#[derive(Deserialize)]
struct RenderSpec {
    jpeg: PathBuf,
    pins: PathBuf,
}

#[derive(Deserialize, Clone)]
struct PatchSpec {
    id: String,
    kind: String,
    rect: [u32; 4],
}

struct Args {
    patches: PathBuf,
    out: PathBuf,
    overlay: Option<PathBuf>,
    pins: Option<PathBuf>,
    foreign_pins_dry_run: bool,
    renders: Option<PathBuf>,
    equivalence_basis: Option<String>,
    cap_black: bool,
    cap_black_offset: BTreeMap<String, f64>,
}

fn parse_args() -> Result<Args> {
    let mut positional = Vec::new();
    let mut overlay = None;
    let mut pins = None;
    let mut foreign_pins_dry_run = false;
    let mut renders = None;
    let mut equivalence_basis = None;
    let mut cap_black = false;
    let mut cap_black_offset = BTreeMap::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--overlay" => overlay = Some(PathBuf::from(args.next().context("--overlay PATH")?)),
            "--pins" => pins = Some(PathBuf::from(args.next().context("--pins BUNDLE_DIR")?)),
            "--foreign-pins-dry-run" => foreign_pins_dry_run = true,
            "--renders" => {
                renders = Some(PathBuf::from(
                    args.next().context("--renders RENDERS.json")?,
                ));
            }
            "--firmware-equivalence-basis" => {
                equivalence_basis = Some(args.next().context("--firmware-equivalence-basis TEXT")?);
            }
            "--cap-black" => cap_black = true,
            "--cap-black-offset" => {
                for item in args
                    .next()
                    .context("--cap-black-offset PLANE=DN,...")?
                    .split(',')
                {
                    let (plane, dn) = item.split_once('=').with_context(|| {
                        format!("--cap-black-offset item {item} is not PLANE=DN")
                    })?;
                    cap_black_offset.insert(plane.to_owned(), dn.parse::<f64>()?);
                }
            }
            _ => positional.push(PathBuf::from(arg)),
        }
    }
    let [patches, out]: [PathBuf; 2] = positional
        .try_into()
        .map_err(|_| {
            anyhow!(
                "usage: dark_chart_extract PATCHES.json OUT.json [--overlay OUT.png] [--pins BUNDLE_DIR [--foreign-pins-dry-run] [--firmware-equivalence-basis TEXT]] [--renders RENDERS.json] [--cap-black [--cap-black-offset PLANE=DN,...]]"
            )
        })?;
    Ok(Args {
        patches,
        out,
        overlay,
        pins,
        foreign_pins_dry_run,
        renders,
        equivalence_basis,
        cap_black,
        cap_black_offset,
    })
}

/// Original 8-bit RGB codes in stored orientation.
struct Codes {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

impl Codes {
    fn decode(bytes: &[u8]) -> Result<Self> {
        let options = DecoderOptions::default()
            .jpeg_set_out_colorspace(ColorSpace::RGB)
            .set_use_unsafe(false);
        let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
        let data = decoder
            .decode()
            .map_err(|error| anyhow!("JPEG decode: {error}"))?;
        let info = decoder.info().context("JPEG frame header")?;
        let (width, height) = (u32::from(info.width), u32::from(info.height));
        ensure!(
            data.len() == width as usize * height as usize * 3,
            "JPEG sample count"
        );
        Ok(Self {
            width,
            height,
            data,
        })
    }

    fn triplets(&self, rect: [u32; 4]) -> Vec<[u8; 3]> {
        let mut out = Vec::new();
        for y in rect[1]..rect[3] {
            for x in rect[0]..rect[2] {
                let i = (y as usize * self.width as usize + x as usize) * 3;
                out.push([self.data[i], self.data[i + 1], self.data[i + 2]]);
            }
        }
        out
    }
}

/// Undemosaiced CFA plane plus the levels and geometry rawler reports.
struct Cfa {
    image: RawImage,
    values: Vec<u16>,
    black: Vec<f32>,
    black_dims: (usize, usize),
    white: Vec<f32>,
    white_dims: (usize, usize),
    black_from_active_area: bool,
    crop: (usize, usize),
    tile: usize,
    plane_names: Vec<&'static str>,
}

impl Cfa {
    fn decode(bytes: &[u8]) -> Result<Self> {
        let source = rawler::rawsource::RawSource::new_from_slice(bytes);
        let image = rawler::decode(&source, &RawDecodeParams::default())
            .map_err(|error| anyhow!("rawler decode: {error:?}"))?;
        ensure!(image.cpp == 1, "RAW has {} components per pixel", image.cpp);
        let RawPhotometricInterpretation::Cfa(config) = &image.photometric else {
            bail!("RAW is not CFA data");
        };
        let tile = match (config.cfa.width, config.cfa.height) {
            (6, 6) => 6,
            (2, 2) => 2,
            other => bail!("unsupported CFA size {other:?}"),
        };
        let values = match &image.data {
            RawImageData::Integer(values) => values.clone(),
            RawImageData::Float(_) => bail!("floating-point RAW data is not supported here"),
        };
        let black = image.blacklevel.as_vec();
        let black_dims = if black.len() == 1 {
            (1, 1)
        } else {
            (
                image.blacklevel.width.max(1),
                image.blacklevel.height.max(1),
            )
        };
        let white = image.whitelevel.as_vec();
        let white_dims = if white.len() == config.cfa.width * config.cfa.height {
            (config.cfa.width, config.cfa.height)
        } else if white.len() == 4 && tile == 2 {
            (2, 2)
        } else {
            (1, 1)
        };
        let crop = image
            .active_area
            .map_or((0, 0), |rect| (rect.p.x, rect.p.y));
        // looklab-raw indexes black levels from the active area for DNG and from the sensor origin otherwise.
        let black_from_active_area = bytes.starts_with(b"II") || bytes.starts_with(b"MM");
        let plane_names = if tile == 6 {
            vec!["R", "G", "B"]
        } else {
            vec!["R", "G1", "G2", "B"]
        };
        Ok(Self {
            image,
            values,
            black,
            black_dims,
            white,
            white_dims,
            black_from_active_area,
            crop,
            tile,
            plane_names,
        })
    }

    fn cfa(&self) -> &rawler::CFA {
        match &self.image.photometric {
            RawPhotometricInterpretation::Cfa(config) => &config.cfa,
            _ => unreachable!("checked at decode"),
        }
    }

    fn black_at(&self, x: usize, y: usize) -> f64 {
        let (bx, by) = if self.black_from_active_area {
            (x - self.crop.0, y - self.crop.1)
        } else {
            (x, y)
        };
        let i = if self.black.len() == 1 {
            0
        } else {
            (by % self.black_dims.1) * self.black_dims.0 + bx % self.black_dims.0
        };
        f64::from(self.black[i])
    }

    fn white_at(&self, x: usize, y: usize) -> f64 {
        let i = if self.white.len() == 1 {
            0
        } else {
            (y % self.white_dims.1) * self.white_dims.0 + x % self.white_dims.0
        };
        f64::from(self.white[i])
    }

    /// Plane index of a site: R/G/B for X-Trans, R/G1/G2/B for Bayer (G1 on the red row).
    fn plane_at(&self, x: usize, y: usize) -> usize {
        let color = self.cfa().color_at(y, x);
        if self.tile == 6 {
            return color;
        }
        match color {
            0 => 0,
            2 => 3,
            _ => {
                let row_has_red = (0..2).any(|dx| self.cfa().color_at(y, (x & !1) + dx) == 0);
                if row_has_red { 1 } else { 2 }
            }
        }
    }

    fn plane_levels(&self) -> (Vec<f64>, f64) {
        let mut sums = vec![(0.0, 0usize); self.plane_names.len()];
        for y in self.crop.1..self.crop.1 + 6 * self.tile {
            for x in self.crop.0..self.crop.0 + 6 * self.tile {
                let plane = self.plane_at(x, y);
                sums[plane].0 += self.black_at(x, y);
                sums[plane].1 += 1;
            }
        }
        (
            sums.iter().map(|(s, n)| s / *n as f64).collect(),
            self.white_at(self.crop.0, self.crop.1),
        )
    }

    fn stats(&self, sites: SiteBox) -> PlaneStats {
        let planes = self.plane_names.len();
        let mut acc = vec![(0usize, 0.0f64, 0.0f64); planes];
        let mut saturated = 0usize;
        let mut total = 0usize;
        for y in sites.y0..=sites.y1 {
            for x in sites.x0..=sites.x1 {
                let raw = f64::from(self.values[y * self.image.width + x]);
                let value = raw - self.black_at(x, y);
                let a = &mut acc[self.plane_at(x, y)];
                a.0 += 1;
                a.1 += value;
                a.2 += value * value;
                total += 1;
                if raw >= self.white_at(x, y) {
                    saturated += 1;
                }
            }
        }
        PlaneStats {
            planes: acc
                .into_iter()
                .map(|(n, sum, sum_sq)| {
                    let n_f = n as f64;
                    let mean = sum / n_f;
                    let var = (sum_sq - n_f * mean * mean) / (n_f - 1.0);
                    (n, mean, var, (var / n_f).sqrt())
                })
                .collect(),
            saturation_fraction: saturated as f64 / total as f64,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SiteBox {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

struct PlaneStats {
    /// Per plane: count, black-subtracted mean, variance, standard error.
    planes: Vec<(usize, f64, f64, f64)>,
    saturation_fraction: f64,
}

/// JPEG pixel to CFA sensor coordinates through the 0 EV alignment.
struct Mapping {
    alignment: Alignment,
    jpeg_size: (u32, u32),
    raw_size: (u32, u32),
    crop: (usize, usize),
    tile: usize,
    sensor: (usize, usize),
}

impl Mapping {
    fn point(&self, x: f64, y: f64) -> (f64, f64) {
        let (rx, ry) = self.alignment.jpeg_to_raw(
            x,
            y,
            self.jpeg_size.0,
            self.jpeg_size.1,
            self.raw_size.0,
            self.raw_size.1,
        );
        // Reduced pixel i spans CFA columns crop + tile·i .. crop + tile·i + tile − 1.
        let t = self.tile as f64;
        (
            self.crop.0 as f64 + t * rx + (t - 1.0) / 2.0,
            self.crop.1 as f64 + t * ry + (t - 1.0) / 2.0,
        )
    }

    /// Edges `[left, top, right, bottom]` of the CFA box inscribed in a mapped JPEG rectangle with half-open pixel bounds.
    fn rect(&self, rect: [u32; 4]) -> [f64; 4] {
        let (x0, y0) = (f64::from(rect[0]), f64::from(rect[1]));
        let (x1, y1) = (f64::from(rect[2]) - 1.0, f64::from(rect[3]) - 1.0);
        let corners = [
            self.point(x0, y0),
            self.point(x1, y0),
            self.point(x0, y1),
            self.point(x1, y1),
        ];
        [
            corners[0].0.max(corners[2].0),
            corners[0].1.max(corners[1].1),
            corners[1].0.min(corners[3].0),
            corners[2].1.min(corners[3].1),
        ]
    }

    fn sites(&self, edges: [f64; 4]) -> Option<SiteBox> {
        let x0 = edges[0].ceil();
        let y0 = edges[1].ceil();
        let x1 = edges[2].floor();
        let y1 = edges[3].floor();
        if x0 < 0.0
            || y0 < 0.0
            || x1 >= self.sensor.0 as f64
            || y1 >= self.sensor.1 as f64
            || x1 < x0
            || y1 < y0
        {
            return None;
        }
        Some(SiteBox {
            x0: x0 as usize,
            y0: y0 as usize,
            x1: x1 as usize,
            y1: y1 as usize,
        })
    }
}

fn inner_rect(rect: [u32; 4]) -> [u32; 4] {
    let (w, h) = (rect[2] - rect[0], rect[3] - rect[1]);
    [
        rect[0] + w / 4,
        rect[1] + h / 4,
        rect[2] - w / 4,
        rect[3] - h / 4,
    ]
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn read(base: &Path, path: &Path) -> Result<(PathBuf, Vec<u8>)> {
    let full = base.join(path);
    let bytes = std::fs::read(&full).with_context(|| format!("reading {}", full.display()))?;
    Ok((full, bytes))
}

fn jpeg_space(space: OutputSpace) -> RgbSpace {
    match space {
        OutputSpace::Srgb => RgbSpace::Srgb,
        OutputSpace::AdobeRgb => RgbSpace::AdobeRgb,
    }
}

/// Linear-interpolated quantile of a 256-bin histogram, numpy's default method.
fn quantile(hist: &[u64; 256], n: u64, p: f64) -> f64 {
    let position = p * (n - 1) as f64;
    let low = position.floor() as u64;
    let frac = position - low as f64;
    let at = |k: u64| -> f64 {
        let mut seen = 0;
        for (code, count) in hist.iter().enumerate() {
            seen += count;
            if seen > k {
                return code as f64;
            }
        }
        255.0
    };
    let a = at(low);
    if frac == 0.0 {
        a
    } else {
        a + frac * (at(low + 1) - a)
    }
}

fn jpeg_stats(triplets: &[[u8; 3]], space: RgbSpace) -> Value {
    let n = triplets.len() as u64;
    let mut hist = [[0u64; 256]; 3];
    let mut modal: BTreeMap<[u8; 3], u64> = BTreeMap::new();
    let (mut zero_counts, mut all_zero, mut two_zero, mut one_zero) = ([0u64; 3], 0u64, 0u64, 0u64);
    let mut sum = [0.0f64; 3];
    let mut sum_sq = [0.0f64; 3];
    let mut decoded_sum = [0.0f64; 3];
    for t in triplets {
        let mut zeros = 0;
        for c in 0..3 {
            let code = t[c];
            hist[c][usize::from(code)] += 1;
            let v = f64::from(code);
            sum[c] += v;
            sum_sq[c] += v * v;
            decoded_sum[c] += space.decode(v / 255.0);
            if code == 0 {
                zero_counts[c] += 1;
                zeros += 1;
            }
        }
        match zeros {
            3 => all_zero += 1,
            2 => two_zero += 1,
            1 => one_zero += 1,
            _ => {}
        }
        *modal.entry(*t).or_default() += 1;
    }
    let n_f = n as f64;
    let mean: Vec<f64> = sum.iter().map(|s| s / n_f).collect();
    let sd: Vec<f64> = (0..3)
        .map(|c| {
            ((sum_sq[c] - n_f * mean[c] * mean[c]) / (n_f - 1.0))
                .max(0.0)
                .sqrt()
        })
        .collect();
    let (modal_triplet, _) = modal
        .iter()
        .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
        .expect("non-empty patch");
    let bytes: Vec<u8> = triplets.iter().flatten().copied().collect();
    json!({
        "hist": hist.iter().map(|h| h.to_vec()).collect::<Vec<_>>(),
        "counts_0_8": hist.iter().map(|h| h[..9].to_vec()).collect::<Vec<_>>(),
        "zero_fraction": zero_counts.iter().map(|z| *z as f64 / n_f).collect::<Vec<_>>(),
        "median": hist.iter().map(|h| quantile(h, n, 0.5)).collect::<Vec<_>>(),
        "mean": mean,
        "sd": sd,
        "p05": hist.iter().map(|h| quantile(h, n, 0.05)).collect::<Vec<_>>(),
        "p95": hist.iter().map(|h| quantile(h, n, 0.95)).collect::<Vec<_>>(),
        "all_zero": all_zero as f64 / n_f,
        "exactly_two_zero": two_zero as f64 / n_f,
        "exactly_one_zero": one_zero as f64 / n_f,
        "modal_triplet": modal_triplet.to_vec(),
        "mean_decoded": decoded_sum.iter().map(|s| s / n_f).collect::<Vec<_>>(),
        "decoded_mean": mean.iter().map(|m| space.decode(m / 255.0)).collect::<Vec<_>>(),
        "triplets_b64": base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

/// DQT tables (zigzag order as stored), SOF sampling factors and the ICC description.
fn jpeg_markers(bytes: &[u8]) -> (Vec<Vec<u16>>, String, Option<String>) {
    let mut tables = Vec::new();
    let mut subsampling = "unknown".to_owned();
    let mut icc = Vec::new();
    let mut index = 2usize;
    while index + 4 <= bytes.len() && bytes[index] == 0xFF {
        let marker = bytes[index + 1];
        if marker == 0xD8 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 || marker == 0xFF {
            index += if marker == 0xFF { 1 } else { 2 };
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        let length = usize::from(u16::from_be_bytes([bytes[index + 2], bytes[index + 3]]));
        let Some(payload) = bytes.get(index + 4..index + 2 + length) else {
            break;
        };
        match marker {
            0xDB => {
                let mut p = 0;
                while p < payload.len() {
                    let wide = payload[p] >> 4 == 1;
                    p += 1;
                    let size = if wide { 128 } else { 64 };
                    let Some(entries) = payload.get(p..p + size) else {
                        break;
                    };
                    tables.push(if wide {
                        entries
                            .chunks(2)
                            .map(|c| u16::from_be_bytes([c[0], c[1]]))
                            .collect()
                    } else {
                        entries.iter().map(|&v| u16::from(v)).collect()
                    });
                    p += size;
                }
            }
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                let components = usize::from(payload.get(5).copied().unwrap_or(0));
                let factors: Vec<(u8, u8)> = (0..components)
                    .filter_map(|c| payload.get(7 + 3 * c).map(|hv| (hv >> 4, hv & 0x0F)))
                    .collect();
                subsampling = match factors.as_slice() {
                    [(2, 1), (1, 1), (1, 1)] => "4:2:2".to_owned(),
                    [(2, 2), (1, 1), (1, 1)] => "4:2:0".to_owned(),
                    [(1, 1), (1, 1), (1, 1)] => "4:4:4".to_owned(),
                    other => format!("{other:?}"),
                };
            }
            0xE2 => {
                if let Some(chunk) = payload.strip_prefix(b"ICC_PROFILE\0") {
                    icc.extend_from_slice(chunk.get(2..).unwrap_or_default());
                }
            }
            _ => {}
        }
        index += 2 + length;
    }
    (tables, subsampling, icc_description(&icc))
}

fn icc_description(icc: &[u8]) -> Option<String> {
    let be32 = |at: usize| {
        icc.get(at..at + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
    };
    let count = be32(128)?;
    for entry in 0..count {
        let base = 132 + 12 * entry;
        if icc.get(base..base + 4)? != b"desc" {
            continue;
        }
        let (offset, size) = (be32(base + 4)?, be32(base + 8)?);
        let tag = icc.get(offset..offset + size)?;
        return match tag.get(..4)? {
            b"desc" => {
                let len = u32::from_be_bytes(tag.get(8..12)?.try_into().ok()?) as usize;
                let text = tag.get(12..12 + len)?;
                Some(
                    String::from_utf8_lossy(text)
                        .trim_end_matches('\0')
                        .to_owned(),
                )
            }
            b"mluc" => {
                let len = u32::from_be_bytes(tag.get(20..24)?.try_into().ok()?) as usize;
                let at = u32::from_be_bytes(tag.get(24..28)?.try_into().ok()?) as usize;
                let units: Vec<u16> = tag
                    .get(at..at + len)?
                    .chunks(2)
                    .map(|c| u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)]))
                    .collect();
                Some(String::from_utf16_lossy(&units))
            }
            _ => None,
        };
    }
    None
}

/// `exiftool -j -G1` of one file, keyed `Group:Tag`.
fn exif(path: &Path) -> Result<BTreeMap<String, Value>> {
    let output = Command::new("exiftool")
        .args(["-j", "-G1", "-api", "LargeFileSupport=1"])
        .arg(path)
        .env("LC_ALL", "C")
        .output()
        .context("running exiftool (needed for makernote settings)")?;
    ensure!(
        output.status.success(),
        "exiftool failed on {}",
        path.display()
    );
    let mut parsed: Vec<BTreeMap<String, Value>> = serde_json::from_slice(&output.stdout)?;
    parsed.pop().context("exiftool returned no record")
}

fn text(tags: &BTreeMap<String, Value>, key: &str) -> Option<String> {
    tags.get(key).map(|v| match v {
        Value::String(s) => s.trim().to_owned(),
        other => other.to_string(),
    })
}

fn number(tags: &BTreeMap<String, Value>, key: &str) -> Option<f64> {
    match tags.get(key)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let s = s.trim_end_matches(" mm");
            if let Some((a, b)) = s.split_once('/') {
                Some(a.parse::<f64>().ok()? / b.parse::<f64>().ok()?)
            } else {
                s.parse().ok()
            }
        }
        _ => None,
    }
}

fn row(
    name: &str,
    expected: &str,
    observed: Option<String>,
    ok: impl FnOnce(&str) -> bool,
) -> Value {
    let verdict = observed.as_deref().map(ok);
    json!({"name": name, "expected": expected, "observed": observed, "ok": verdict})
}

fn settings(
    label: &str,
    jpeg: &BTreeMap<String, Value>,
    raw: &BTreeMap<String, Value>,
    reference: Option<&BTreeMap<String, Value>>,
    detected_space: &str,
    jpeg_size: (u32, u32),
) -> Vec<Value> {
    let model = text(jpeg, "IFD0:Model").unwrap_or_default();
    let base_iso = match model.as_str() {
        "X-T4" => Some(160.0),
        "X-M1" => Some(200.0),
        _ => None,
    };
    let zero = |s: &str| s == "0" || s.starts_with("0 ");
    let mut rows = vec![
        row("camera", "X-T4 or X-M1", Some(model.clone()), |s| {
            matches!(s, "X-T4" | "X-M1")
        }),
        row(
            "exposure program",
            "Manual",
            text(jpeg, "ExifIFD:ExposureProgram"),
            |s| s == "Manual",
        ),
        row(
            "ISO",
            &base_iso.map_or("lowest native".to_owned(), |iso| format!("{iso}")),
            number(jpeg, "ExifIFD:ISO").map(|v| format!("{v}")),
            |s| base_iso.is_some_and(|iso| s.parse::<f64>().ok() == Some(iso)),
        ),
        row(
            "film simulation",
            "Provia/Standard",
            text(jpeg, "FujiFilm:FilmMode"),
            |s| s.contains("Provia"),
        ),
        row(
            "dynamic range setting",
            "Manual (not Auto)",
            text(jpeg, "FujiFilm:DynamicRangeSetting"),
            |s| s == "Manual",
        ),
        row(
            "development dynamic range",
            "100",
            text(jpeg, "FujiFilm:DevelopmentDynamicRange"),
            |s| s == "100",
        ),
        row(
            "D-range priority",
            "Off",
            text(jpeg, "FujiFilm:DRangePriority"),
            |s| s == "Off",
        ),
        if label == AUTO_FRAME {
            row(
                "white balance",
                "Auto (this frame only)",
                text(jpeg, "FujiFilm:WhiteBalance"),
                |s| s == "Auto",
            )
        } else {
            row(
                "white balance",
                "Custom (or fixed Kelvin)",
                text(jpeg, "FujiFilm:WhiteBalance"),
                |s| s.starts_with("Custom") || s.starts_with("Kelvin"),
            )
        },
        row(
            "white balance shift",
            "Red +0, Blue +0",
            text(jpeg, "FujiFilm:WhiteBalanceFineTune"),
            |s| s == "Red +0, Blue +0",
        ),
        row(
            "highlight tone",
            "0",
            text(jpeg, "FujiFilm:HighlightTone"),
            zero,
        ),
        row("shadow tone", "0", text(jpeg, "FujiFilm:ShadowTone"), zero),
        row("color", "0", text(jpeg, "FujiFilm:Saturation"), zero),
        row("sharpness", "0", text(jpeg, "FujiFilm:Sharpness"), zero),
        row(
            "noise reduction",
            "0",
            text(jpeg, "FujiFilm:NoiseReduction"),
            zero,
        ),
        row("clarity", "0", text(jpeg, "FujiFilm:Clarity"), zero),
        row(
            "color chrome effect",
            "Off",
            text(jpeg, "FujiFilm:ColorChromeEffect"),
            |s| s == "Off",
        ),
        row(
            "color chrome FX blue",
            "Off",
            text(jpeg, "FujiFilm:ColorChromeFXBlue"),
            |s| s == "Off",
        ),
        row(
            "grain",
            "Off",
            text(jpeg, "FujiFilm:GrainEffectRoughness"),
            |s| s == "Off",
        ),
        row(
            "smooth skin",
            "Off",
            text(jpeg, "FujiFilm:SmoothSkinEffect"),
            |s| s == "Off",
        ),
        row(
            "long exposure NR",
            "Off",
            text(jpeg, "FujiFilm:LongExposureNoiseReduction"),
            |s| s == "Off",
        ),
        row(
            "shutter type",
            "Mechanical",
            text(jpeg, "FujiFilm:ShutterType"),
            |s| s == "Mechanical",
        ),
        row(
            "JPEG quality",
            "FINE",
            text(jpeg, "FujiFilm:Quality"),
            |s| s == "FINE",
        ),
        row(
            "JPEG size",
            "L 3:2 (the RAF's cropped size)",
            Some(format!("{}x{}", jpeg_size.0, jpeg_size.1)),
            |s| {
                text(raw, "RAF:RawImageCroppedSize")
                    .map_or(jpeg_size.0 * 2 == jpeg_size.1 * 3, |crop| crop == s)
            },
        ),
        row(
            "colour space (EXIF)",
            "sRGB",
            text(jpeg, "ExifIFD:ColorSpace"),
            |s| s == "sRGB",
        ),
        row(
            "colour space (decoded)",
            "sRGB",
            Some(detected_space.to_owned()),
            |s| s == "sRGB",
        ),
        row(
            "RAW compression",
            "Uncompressed or Lossless",
            text(raw, "RAF:RAFCompression"),
            |s| s == "Uncompressed" || s.starts_with("Lossless"),
        ),
        json!({"name": "aperture", "expected": "recorded; the same in every frame (checked below)",
               "observed": number(jpeg, "ExifIFD:FNumber").map(|v| format!("{v}")), "ok": Value::Null}),
        row(
            "image generation",
            "Original Image",
            text(jpeg, "FujiFilm:ImageGeneration"),
            |s| s == "Original Image",
        ),
        json!({"name": "lens corrections", "expected": "default, recorded",
               "observed": text(jpeg, "FujiFilm:LensModulationOptimizer").map(|s| format!("LMO {s}")),
               "ok": Value::Null}),
        json!({"name": "lens", "expected": "recorded", "observed": text(jpeg, "ExifIFD:LensModel"), "ok": Value::Null}),
        json!({"name": "exposure time", "expected": "varies by frame", "observed": text(jpeg, "ExifIFD:ExposureTime"), "ok": Value::Null}),
    ];
    if model == "X-M1" {
        rows.retain(|r| !X_M1_ABSENT.contains(&r["name"].as_str().unwrap_or("")));
    }
    if let Some(reference) = reference {
        let keys: Vec<&str> = [
            "ExifIFD:ISO",
            "ExifIFD:FNumber",
            "ExifIFD:FocalLength",
            "FujiFilm:WhiteBalance",
            "FujiFilm:FilmMode",
            "FujiFilm:DevelopmentDynamicRange",
        ]
        .into_iter()
        .filter(|k| label != AUTO_FRAME || *k != "FujiFilm:WhiteBalance")
        .collect();
        let differing: Vec<&str> = keys
            .iter()
            .copied()
            .filter(|k| jpeg.get(*k) != reference.get(*k))
            .collect();
        let name = if label == AUTO_FRAME {
            "same as 0 EV (ISO, aperture, focal length, film simulation, DR)"
        } else {
            "same as 0 EV (ISO, aperture, focal length, WB, film simulation, DR)"
        };
        rows.push(json!({
            "name": name,
            "expected": "identical",
            "observed": if differing.is_empty() { "identical".to_owned() } else { format!("differs: {}", differing.join(", ")) },
            "ok": differing.is_empty(),
        }));
    }
    rows
}

/// Section F scores for patches given as `(id, kind, camera, observed)`; `Err` says why the
/// render cannot be scored.
fn score_patches(
    pins: &pins::Pins,
    context: &pins::FrameContext<'_>,
    items: &[(String, String, [f64; 3], [f64; 3])],
) -> std::result::Result<Vec<Value>, String> {
    let mut predictors: Option<colour::Predictors> = None;
    let mut out = Vec::new();
    for (id, kind, camera, observed) in items {
        let composed = pins.compose(*camera, context)?;
        if !composed.chroma_available {
            return Err(format!(
                "no pinned body WB offset for class {} on {}",
                composed.wb_class.as_deref().unwrap_or("unknown"),
                composed.frame_body
            ));
        }
        let predictors = predictors.get_or_insert_with(|| colour::Predictors::new(&composed.look));
        let mut scored = predictors.score(composed.xyz, *observed);
        scored["id"] = json!(id);
        scored["kind"] = json!(kind);
        scored["observed"] = json!(observed);
        scored["zero_channels"] = json!((0..3).filter(|&c| observed[c] < 0.5).collect::<Vec<_>>());
        out.push(scored);
    }
    Ok(out)
}

/// One section F render entry; `settings_ok` covers the rows the caller checked.
#[allow(clippy::too_many_arguments)]
fn colour_entry(
    pins: &pins::Pins,
    jpeg_path: &Path,
    jpeg_bytes: &[u8],
    firmware: Option<&str>,
    settings: Vec<Value>,
    settings_ok: bool,
    scored: std::result::Result<Vec<Value>, String>,
    unscored_settings: &str,
) -> Value {
    let (patches, failure) = match scored {
        Ok(patches) => (patches, None),
        Err(reason) => (Vec::new(), Some(reason)),
    };
    let reason = match (failure, settings_ok) {
        (Some(reason), _) => Some(reason),
        (None, false) => Some(unscored_settings.to_owned()),
        (None, true) => None,
    };
    json!({
        "family": pins.family_id(),
        "jpeg": jpeg_path.display().to_string(),
        "jpeg_sha256": sha256(jpeg_bytes),
        "firmware": firmware,
        "settings": settings,
        "pins": pins.describe(),
        "firmware_note": pins.firmware_note(firmware),
        "firmware_equivalence": pins.firmware_note(firmware).and(pins.equivalence_basis()),
        "scored": reason.is_none(),
        "reason": reason,
        "patches": patches,
    })
}

/// Section F checks of one re-render against the 0 EV JPEG: the same capture and development,
/// with only the film simulation changed to the realization's family.
fn render_settings(
    jpeg: &BTreeMap<String, Value>,
    reference: &BTreeMap<String, Value>,
    family: &str,
    detected_space: &str,
    size: (u32, u32),
    reference_size: (u32, u32),
    firmware: Option<&str>,
) -> Vec<Value> {
    let differing = |keys: &[&str]| -> String {
        let keys: Vec<&str> = keys
            .iter()
            .copied()
            .filter(|k| jpeg.get(*k) != reference.get(*k))
            .collect();
        if keys.is_empty() {
            "identical".to_owned()
        } else {
            format!("differs: {}", keys.join(", "))
        }
    };
    vec![
        row(
            "film simulation",
            family,
            text(jpeg, "FujiFilm:FilmMode"),
            |s| colour::film_mode_matches(family, s),
        ),
        row(
            "same capture as the 0 EV frame (date and time, shutter, aperture, ISO, focal length)",
            "identical",
            Some(differing(&[
                "ExifIFD:DateTimeOriginal",
                "ExifIFD:ExposureTime",
                "ExifIFD:FNumber",
                "ExifIFD:ISO",
                "ExifIFD:FocalLength",
            ])),
            |s| s == "identical",
        ),
        row(
            "development as the 0 EV JPEG apart from the film simulation",
            "identical",
            Some(differing(&[
                "FujiFilm:WhiteBalance",
                "FujiFilm:WhiteBalanceFineTune",
                "FujiFilm:DynamicRangeSetting",
                "FujiFilm:DevelopmentDynamicRange",
                "FujiFilm:DRangePriority",
                "FujiFilm:HighlightTone",
                "FujiFilm:ShadowTone",
                "FujiFilm:Saturation",
                "FujiFilm:Sharpness",
                "FujiFilm:NoiseReduction",
                "FujiFilm:Clarity",
                "FujiFilm:ColorChromeEffect",
                "FujiFilm:ColorChromeFXBlue",
                "FujiFilm:GrainEffectRoughness",
                "FujiFilm:SmoothSkinEffect",
                "ExifIFD:ColorSpace",
            ])),
            |s| s == "identical",
        ),
        row(
            "JPEG size",
            &format!("{}x{} (the 0 EV JPEG)", reference_size.0, reference_size.1),
            Some(format!("{}x{}", size.0, size.1)),
            |_| size == reference_size,
        ),
        row(
            "colour space (decoded)",
            "sRGB",
            Some(detected_space.to_owned()),
            |s| s == "sRGB",
        ),
        row(
            "converter firmware",
            "recorded",
            firmware.map(str::to_owned),
            |_| true,
        ),
        json!({"name": "image generation", "expected": "recorded", "observed": text(jpeg, "FujiFilm:ImageGeneration"), "ok": Value::Null}),
    ]
}

/// The JPEG converter's firmware from IFD0 Software, else the RAF's capture firmware.
fn converter_firmware(
    jpeg: &BTreeMap<String, Value>,
    raw: Option<&BTreeMap<String, Value>>,
) -> Option<String> {
    text(jpeg, "IFD0:Software")
        .and_then(|s| s.rsplit_once("Ver").map(|(_, v)| v.trim().to_owned()))
        .or_else(|| {
            text(raw?, "RAF:FirmwareVersion").map(|v| {
                if v.len() == 4 && v.bytes().all(|b| b.is_ascii_digit()) {
                    format!("{}.{}", v[..2].trim_start_matches('0'), &v[2..])
                } else {
                    v
                }
            })
        })
}

/// The 0 EV frame's measurements that section F reuses for every re-render.
struct Frame0<'a> {
    patches: Vec<(String, String, [u32; 4])>,
    cameras: &'a BTreeMap<String, [f64; 3]>,
    exif: &'a BTreeMap<String, Value>,
    camera_model: &'a str,
    jpeg_size: (u32, u32),
}

fn score_renders(path: &Path, frame0: &Frame0<'_>) -> Result<Value> {
    let base = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let spec: RenderFile = serde_json::from_slice(&std::fs::read(path)?)
        .with_context(|| format!("reading {}", path.display()))?;
    let mut renders = Vec::new();
    for render in &spec.renders {
        let (jpeg_path, bytes) = read(&base, &render.jpeg)?;
        let mut pins = pins::Pins::load(&base.join(&render.pins))?;
        pins.check_body(frame0.camera_model, false)?;
        let codes = Codes::decode(&bytes)?;
        let jpeg = decode_jpeg(&bytes).map_err(|e| anyhow!("{e}"))?;
        let space = jpeg_space(jpeg.space);
        let space_name = match jpeg.space {
            OutputSpace::Srgb => "sRGB",
            OutputSpace::AdobeRgb => "Adobe RGB",
        };
        let tags = exif(&jpeg_path)?;
        let firmware = converter_firmware(&tags, None);
        let family = pins.family_id().to_owned();
        let settings = render_settings(
            &tags,
            frame0.exif,
            &family,
            space_name,
            (codes.width, codes.height),
            frame0.jpeg_size,
            firmware.as_deref(),
        );
        let settings_ok = settings
            .iter()
            .filter(|r| r["name"] != "image generation")
            .all(|r| r["ok"] == json!(true));
        let wb = text(&tags, "FujiFilm:WhiteBalance");
        let dr = text(&tags, "FujiFilm:DevelopmentDynamicRange");
        let context = pins::FrameContext {
            camera_model: frame0.camera_model,
            wb_mode: wb.as_deref(),
            dr_percent: dr.as_deref(),
            firmware: firmware.as_deref(),
        };
        let mut items = Vec::new();
        let scored = if (codes.width, codes.height) == frame0.jpeg_size {
            for (id, kind, inner) in &frame0.patches {
                let Some(camera) = frame0.cameras.get(id) else {
                    continue;
                };
                let stats = jpeg_stats(&codes.triplets(*inner), space);
                let median: Vec<f64> = stats["median"]
                    .as_array()
                    .context("JPEG median")?
                    .iter()
                    .filter_map(Value::as_f64)
                    .collect();
                items.push((
                    id.clone(),
                    kind.clone(),
                    *camera,
                    [median[0], median[1], median[2]],
                ));
            }
            score_patches(&pins, &context, &items)
        } else {
            Err("JPEG size differs from the 0 EV JPEG".to_owned())
        };
        renders.push(colour_entry(
            &pins,
            &jpeg_path,
            &bytes,
            firmware.as_deref(),
            settings,
            settings_ok,
            scored,
            "settings differ from the 0 EV capture; see the rows",
        ));
    }
    Ok(json!({"available": true, "definitions": colour::definitions(), "renders": renders}))
}

/// Green plane of the reduced demosaic in sensor order.
fn green(raw: &DecodedRaw) -> Vec<f64> {
    raw.rgb.chunks(3).map(|p| f64::from(p[1])).collect()
}

/// Integer-shift normalized cross-correlation of `b` against `a` over `region` (reduced pixels).
fn register(a: &[f64], b: &[f64], width: usize, region: [usize; 4]) -> ((i64, i64), f64, f64) {
    let ncc = |dx: i64, dy: i64| -> f64 {
        let (mut n, mut sa, mut sb, mut saa, mut sbb, mut sab) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        for y in region[1]..region[3] {
            for x in region[0]..region[2] {
                let (xb, yb) = (x as i64 + dx, y as i64 + dy);
                if xb < 0 || yb < 0 || xb as usize >= width || yb as usize * width >= b.len() {
                    continue;
                }
                let va = a[y * width + x];
                let vb = b[yb as usize * width + xb as usize];
                n += 1.0;
                sa += va;
                sb += vb;
                saa += va * va;
                sbb += vb * vb;
                sab += va * vb;
            }
        }
        let cov = sab - sa * sb / n;
        let denom = ((saa - sa * sa / n) * (sbb - sb * sb / n)).sqrt();
        if denom > 0.0 { cov / denom } else { 0.0 }
    };
    let mut best = ((0, 0), f64::NEG_INFINITY);
    for dy in -REGISTRATION_SEARCH..=REGISTRATION_SEARCH {
        for dx in -REGISTRATION_SEARCH..=REGISTRATION_SEARCH {
            let c = ncc(dx, dy);
            if c > best.1 {
                best = ((dx, dy), c);
            }
        }
    }
    (best.0, best.1, ncc(0, 0))
}

/// Normalised XYZ-to-camera matrix at D65 inverted, so WB-balanced camera RGB (1, 1, 1) is D65.
fn raw_camera_to_xyz(raw: &DecodedRaw) -> Option<Mat3> {
    let matrix = raw
        .color_matrices
        .as_ref()?
        .for_illuminant(Illuminant::D65)?
        .xyz_to_camera;
    let white = matrix.mul_vec(D65);
    let mut rows = matrix.0;
    for (row, w) in rows.iter_mut().zip(white) {
        for v in row.iter_mut() {
            *v /= w;
        }
    }
    Mat3(rows).inverse()
}

fn main() -> Result<()> {
    let args = parse_args()?;
    let base = args
        .patches
        .parent()
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let spec: PatchFile = serde_json::from_slice(&std::fs::read(&args.patches)?)?;
    let frame0 = spec
        .frames
        .iter()
        .find(|f| f.label == "0")
        .context("the patch file needs a frame labelled \"0\"")?;
    ensure!(
        !(args.renders.is_some() && spec.frames.iter().any(|f| f.label == AUTO_FRAME)),
        "one section F frame per readout: --renders and a {AUTO_FRAME} frame are both given"
    );
    ensure!(
        spec.patches
            .iter()
            .any(|p| p.id == spec.mid_grey && p.kind == "neutral"),
        "mid_grey must name a neutral patch"
    );

    let (jpeg0_path, jpeg0_bytes) = read(&base, &frame0.jpeg)?;
    let (_, raw0_bytes) = read(&base, &frame0.raw)?;
    let decoded0 = RawlerDecoder
        .decode(&raw0_bytes)
        .map_err(|e| anyhow!("{e}"))?;
    ensure!(
        decoded0.orientation == Orientation::Normal,
        "0 EV RAW orientation {:?}: only unrotated (landscape, EXIF 1) frames are supported",
        decoded0.orientation
    );
    let jpeg0: DecodedJpeg = decode_jpeg(&jpeg0_bytes).map_err(|e| anyhow!("{e}"))?;
    let aligned = prepare_aligned_raw(&decoded0, &jpeg0, &PrepParams::default())
        .map_err(|e| anyhow!("{e}"))?;
    let cfa0 = Cfa::decode(&raw0_bytes)?;
    let mapping = Mapping {
        alignment: *aligned.alignment(),
        jpeg_size: (jpeg0.image.width, jpeg0.image.height),
        raw_size: aligned.size(),
        crop: cfa0.crop,
        tile: cfa0.tile,
        sensor: (cfa0.image.width, cfa0.image.height),
    };
    let residual_cfa = aligned.alignment().residual_px * cfa0.tile as f64;
    let exif0 = exif(&jpeg0_path)?;
    let camera_model = text(&exif0, "IFD0:Model").unwrap_or_default();
    let mut pins = args.pins.as_deref().map(pins::Pins::load).transpose()?;
    if let Some(pins) = &mut pins {
        pins.check_body(&camera_model, args.foreign_pins_dry_run)?;
        if let Some(basis) = &args.equivalence_basis {
            pins.set_equivalence_basis(basis.clone());
        }
    }
    ensure!(
        args.equivalence_basis.is_none() || pins.is_some(),
        "--firmware-equivalence-basis needs --pins"
    );

    struct Geometry {
        spec: PatchSpec,
        inner: [u32; 4],
        status: &'static str,
        sites: Option<SiteBox>,
        margin: Option<f64>,
        gain: f64,
    }
    let geometry: Vec<Geometry> = spec
        .patches
        .iter()
        .map(|p| {
            let inner = inner_rect(p.rect);
            let inside = p.rect[2] <= mapping.jpeg_size.0
                && p.rect[3] <= mapping.jpeg_size.1
                && p.rect[0] < p.rect[2]
                && p.rect[1] < p.rect[3];
            let full = mapping.rect(p.rect);
            let inner_edges = mapping.rect(inner);
            let sites = if inside {
                mapping.sites(inner_edges)
            } else {
                None
            };
            let margin = sites.map(|_| {
                [
                    inner_edges[0] - full[0],
                    inner_edges[1] - full[1],
                    full[2] - inner_edges[2],
                    full[3] - inner_edges[3],
                ]
                .into_iter()
                .fold(f64::INFINITY, f64::min)
            });
            let status = if sites.is_none() {
                "outside"
            } else if inner[2] - inner[0] < MIN_INNER || inner[3] - inner[1] < MIN_INNER {
                "too_small"
            } else {
                "ok"
            };
            // looklab-prep's radial gain at the patch centre, on the reduced RAW grid it was fitted on.
            let (rx, ry) = mapping.alignment.jpeg_to_raw(
                f64::from(inner[0] + inner[2]) / 2.0,
                f64::from(inner[1] + inner[3]) / 2.0,
                mapping.jpeg_size.0,
                mapping.jpeg_size.1,
                mapping.raw_size.0,
                mapping.raw_size.1,
            );
            let (cx, cy) = (
                (f64::from(mapping.raw_size.0) - 1.0) / 2.0,
                (f64::from(mapping.raw_size.1) - 1.0) / 2.0,
            );
            let gain = mapping
                .alignment
                .gain_at(libm::hypot((rx - cx) / cx, (ry - cy) / cy));
            Geometry {
                spec: p.clone(),
                inner,
                status,
                sites,
                margin,
                gain,
            }
        })
        .collect();
    let min_margin = geometry
        .iter()
        .filter_map(|g| g.margin)
        .fold(f64::INFINITY, f64::min);
    let region = {
        let boxes: Vec<SiteBox> = geometry.iter().filter_map(|g| g.sites).collect();
        let t = cfa0.tile;
        let to_reduced = |v: usize, c: usize| v.saturating_sub(c) / t;
        [
            boxes
                .iter()
                .map(|b| to_reduced(b.x0, cfa0.crop.0))
                .min()
                .unwrap_or(0),
            boxes
                .iter()
                .map(|b| to_reduced(b.y0, cfa0.crop.1))
                .min()
                .unwrap_or(0),
            boxes
                .iter()
                .map(|b| to_reduced(b.x1, cfa0.crop.0))
                .max()
                .unwrap_or(0)
                .min(decoded0.width - 1)
                + 1,
            boxes
                .iter()
                .map(|b| to_reduced(b.y1, cfa0.crop.1))
                .max()
                .unwrap_or(0)
                .min(decoded0.height - 1)
                + 1,
        ]
    };

    // With --cap-black the cap frame's pooled plane means over the patch sites are the black level
    // of every lit frame; the cap frame itself keeps rawler's black so section A can test it.
    let black_adjust: Option<Vec<f64>> = if args.cap_black {
        let cap = spec
            .frames
            .iter()
            .find(|f| f.label == "cap")
            .context("--cap-black needs a frame labelled \"cap\"")?;
        let (_, cap_bytes) = read(&base, &cap.raw)?;
        let cap_cfa = Cfa::decode(&cap_bytes)?;
        let mut sums = vec![(0usize, 0.0f64); cap_cfa.plane_names.len()];
        for sites in geometry
            .iter()
            .filter(|g| g.status == "ok")
            .filter_map(|g| g.sites)
        {
            for (sum, (n, mean, _, _)) in sums.iter_mut().zip(cap_cfa.stats(sites).planes) {
                sum.0 += n;
                sum.1 += mean * n as f64;
            }
        }
        ensure!(
            args.cap_black_offset
                .keys()
                .all(|plane| cap_cfa.plane_names.contains(&plane.as_str())),
            "--cap-black-offset names a plane the RAW lacks (planes: {:?})",
            cap_cfa.plane_names
        );
        Some(
            sums.into_iter()
                .zip(&cap_cfa.plane_names)
                .map(|((n, s), name)| {
                    s / n as f64 + args.cap_black_offset.get(*name).copied().unwrap_or(0.0)
                })
                .collect(),
        )
    } else {
        ensure!(
            args.cap_black_offset.is_empty(),
            "--cap-black-offset needs --cap-black"
        );
        None
    };
    let mut frames_out = Vec::new();
    let mut frame0_cameras: BTreeMap<String, [f64; 3]> = BTreeMap::new();
    let mut auto_entry: Option<Value> = None;
    let mut wb_looks = Vec::new();
    let mut greens: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut mid_signal = None;
    let order = ["0", AUTO_FRAME, "-4", "-5.5", "-7", "cap"];
    let mut frames: Vec<&FrameSpec> = spec.frames.iter().collect();
    frames.sort_by_key(|f| {
        order
            .iter()
            .position(|o| *o == f.label)
            .unwrap_or(order.len())
    });
    for frame in frames {
        ensure!(
            order.contains(&frame.label.as_str()),
            "unknown frame label {}",
            frame.label
        );
        let (jpeg_path, jpeg_bytes) = read(&base, &frame.jpeg)?;
        let (raw_path, raw_bytes) = read(&base, &frame.raw)?;
        let codes = Codes::decode(&jpeg_bytes)?;
        ensure!(
            (codes.width, codes.height) == mapping.jpeg_size,
            "frame {} JPEG is {}x{}, the 0 EV JPEG is {}x{}",
            frame.label,
            codes.width,
            codes.height,
            mapping.jpeg_size.0,
            mapping.jpeg_size.1
        );
        let jpeg = decode_jpeg(&jpeg_bytes).map_err(|e| anyhow!("{e}"))?;
        let space = jpeg_space(jpeg.space);
        let space_name = match jpeg.space {
            OutputSpace::Srgb => "sRGB",
            OutputSpace::AdobeRgb => "Adobe RGB",
        };
        let decoded = RawlerDecoder
            .decode(&raw_bytes)
            .map_err(|e| anyhow!("{e}"))?;
        let cfa = Cfa::decode(&raw_bytes)?;
        ensure!(
            (cfa.image.width, cfa.image.height, cfa.crop)
                == (cfa0.image.width, cfa0.image.height, cfa0.crop),
            "frame {} RAW geometry differs from the 0 EV RAW",
            frame.label
        );
        let exif_jpeg = exif(&jpeg_path)?;
        let exif_raw = exif(&raw_path)?;
        let (tables, subsampling, icc) = jpeg_markers(&jpeg_bytes);
        let (black_planes, white_level) = cfa.plane_levels();
        let firmware = converter_firmware(&exif_jpeg, Some(&exif_raw));
        let context_wb = text(&exif_jpeg, "FujiFilm:WhiteBalance");
        let context_dr = text(&exif_jpeg, "FujiFilm:DevelopmentDynamicRange");
        let context = pins::FrameContext {
            camera_model: &camera_model,
            wb_mode: context_wb.as_deref(),
            dr_percent: context_dr.as_deref(),
            firmware: firmware.as_deref(),
        };

        let g = green(&decoded);
        let against = match frame.label.as_str() {
            AUTO_FRAME => Some("0"),
            "-4" => Some("0"),
            "-5.5" => Some("-4"),
            "-7" if greens.contains_key("-5.5") => Some("-5.5"),
            "-7" => Some("-4"),
            "cap" => Some("-7"),
            _ => None,
        };
        let registration = match against.and_then(|a| greens.get(a).map(|r| (a, r))) {
            None if frame.label == "0" => {
                json!({"against": Value::Null, "shift_px": [0.0, 0.0], "correlation": Value::Null,
                "method": "reference frame", "ok": Value::Null, "note": "rectangles are set on this frame"})
            }
            None => json!({"against": against, "shift_px": Value::Null, "correlation": Value::Null,
                "method": "reduced-demosaic green NCC", "ok": Value::Null, "note": "reference frame missing"}),
            Some((reference_label, reference)) => {
                let ((dx, dy), best, at_zero) = register(reference, &g, decoded.width, region);
                let shift = [(dx * cfa.tile as i64) as f64, (dy * cfa.tile as i64) as f64];
                let moved = libm::hypot(shift[0], shift[1]);
                let (ok, note) = if frame.label == "cap" && best < REGISTRATION_MIN_CORRELATION {
                    (
                        Value::Null,
                        "no structure at zero light; not checkable".to_owned(),
                    )
                } else if best < REGISTRATION_MIN_CORRELATION {
                    (
                        json!(false),
                        format!("correlation {best:.3} below {REGISTRATION_MIN_CORRELATION}"),
                    )
                } else if moved >= min_margin {
                    (
                        json!(false),
                        format!(
                            "shift {moved:.0} CFA px reaches the smallest mapping margin {min_margin:.0}"
                        ),
                    )
                } else {
                    (
                        json!(true),
                        format!("correlation at zero shift {at_zero:.3}"),
                    )
                };
                json!({"against": reference_label, "shift_px": shift, "correlation": best,
                    "method": format!("reduced-demosaic green NCC, ±{REGISTRATION_SEARCH} reduced px ({} CFA px)", REGISTRATION_SEARCH * cfa.tile as i64),
                    "ok": ok, "note": note})
            }
        };
        greens.insert(frame.label.clone(), g);

        let camera_to_xyz = pins
            .as_ref()
            .map(|p| p.camera_to_xyz())
            .or_else(|| raw_camera_to_xyz(&decoded));
        let scene_space = if pins.is_some() {
            "XYZ via the pinned body camera_to_xyz (as-shot WB applied)"
        } else {
            "XYZ via the RAW's D65 colour matrix (as-shot WB applied)"
        };
        let mut patches_out = Vec::new();
        let mut colour_items: Vec<(String, String, [f64; 3], [f64; 3])> = Vec::new();
        for g in &geometry {
            let triplets = codes.triplets(g.inner);
            let jpeg_json = jpeg_stats(&triplets, space);
            let Some(sites) = g.sites else {
                patches_out.push(json!({"id": g.spec.id, "kind": g.spec.kind, "status": g.status,
                    "jpeg_rect_inner": g.inner, "pixels": triplets.len(), "jpeg": jpeg_json,
                    "raw": {"planes": {}, "saturation_fraction": Value::Null, "scene_linear": Value::Null,
                            "scene_linear_space": scene_space, "signal_y": Value::Null, "s_ev": Value::Null,
                            "mapping_margin_px": Value::Null, "mapping_residual_px": residual_cfa},
                    "prediction": {"available": false, "reason": "patch outside the mapped RAW"}}));
                continue;
            };
            let mut stats = cfa.stats(sites);
            if let Some(adjust) = black_adjust.as_ref().filter(|_| frame.label != "cap") {
                for (plane, black) in stats.planes.iter_mut().zip(adjust) {
                    plane.1 -= black;
                }
            }
            let planes: serde_json::Map<String, Value> = cfa
                .plane_names
                .iter()
                .zip(&stats.planes)
                .map(|(name, (n, mean, var, se))| {
                    (
                        (*name).to_owned(),
                        json!({"mean": mean, "var": var, "se": se, "count": n}),
                    )
                })
                .collect();
            // Camera RGB normalised to the white-minus-black range, then as-shot WB and the radial gain, as prep samples are.
            let rgb_index: [usize; 3] = if cfa.tile == 6 { [0, 1, 2] } else { [0, 1, 3] };
            let mut camera = [0.0; 3];
            for (c, &plane) in rgb_index.iter().enumerate() {
                let mean = if cfa.tile == 2 && c == 1 {
                    (stats.planes[1].1 * stats.planes[1].0 as f64
                        + stats.planes[2].1 * stats.planes[2].0 as f64)
                        / (stats.planes[1].0 + stats.planes[2].0) as f64
                } else {
                    stats.planes[plane].1
                };
                camera[c] =
                    mean / (white_level - black_planes[plane]) * decoded.as_shot_wb[c] * g.gain;
            }
            if frame.label == "0" {
                frame0_cameras.insert(g.spec.id.clone(), camera);
            }
            let xyz = camera_to_xyz.map(|m| m.mul_vec(camera));
            let signal_y = xyz.map(|v| v[LUMA_Y]);
            if frame.label == "0" && g.spec.id == spec.mid_grey {
                mid_signal = signal_y;
            }
            let scene_linear = xyz.map(|v| {
                RgbSpace::Srgb
                    .xyz_to_rgb_linear(Xyz::from_array(v))
                    .to_array()
            });
            let observed: Vec<f64> = jpeg_json["median"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default();
            let prediction = match &pins {
                None => {
                    json!({"available": false, "reason": "no --pins given", "chroma_available": false})
                }
                Some(pins) => pins.predict(camera, &context, space, &observed),
            };
            if g.status == "ok" && observed.len() == 3 {
                colour_items.push((
                    g.spec.id.clone(),
                    g.spec.kind.clone(),
                    camera,
                    [observed[0], observed[1], observed[2]],
                ));
            }
            patches_out.push(json!({
                "id": g.spec.id, "kind": g.spec.kind, "status": g.status,
                "jpeg_rect_inner": g.inner, "pixels": triplets.len(), "jpeg": jpeg_json,
                "raw": {"planes": planes, "saturation_fraction": stats.saturation_fraction,
                        "scene_linear": scene_linear, "scene_linear_space": scene_space,
                        "signal_y": signal_y, "s_ev": Value::Null,
                        "camera_wb": camera,
                        "wb_ratio": [camera[0] / camera[1], camera[2] / camera[1]],
                        "mapping_margin_px": g.margin, "mapping_residual_px": residual_cfa,
                        "cfa_box": [sites.x0, sites.y0, sites.x1, sites.y1]},
                "prediction": prediction,
            }));
        }
        for patch in &mut patches_out {
            let s = match (patch["raw"]["signal_y"].as_f64(), mid_signal) {
                (Some(y), Some(mid)) if y > 0.0 && mid > 0.0 => json!(libm::log2(y / mid)),
                _ => Value::Null,
            };
            patch["raw"]["s_ev"] = s;
        }
        if let Some(pins) = pins
            .as_ref()
            .filter(|_| matches!(frame.label.as_str(), "0" | AUTO_FRAME))
        {
            let greys: Vec<([f64; 3], [f64; 3])> = colour_items
                .iter()
                .filter(|(_, kind, _, observed)| {
                    kind == "neutral" && observed.iter().all(|&c| c > 2.0 && c < 253.0)
                })
                .map(|(_, _, camera, observed)| (*camera, *observed))
                .collect();
            let unbalanced = pins::FrameContext {
                wb_mode: None,
                ..context
            };
            wb_looks.push(json!({
                "label": frame.label,
                "wb_mode": context_wb.clone(),
                "as_shot_wb": decoded.as_shot_wb,
                "firmware_note": pins.firmware_note(firmware.as_deref()),
                "firmware_equivalence": pins.firmware_note(firmware.as_deref()).and(pins.equivalence_basis()),
                "fit": colour::fit_wb_gains(pins, &unbalanced, &greys)
                    .unwrap_or_else(|reason| json!({"error": reason})),
            }));
            if frame.label == AUTO_FRAME {
                let family = pins.family_id();
                let rows = vec![
                    row(
                        "film simulation",
                        family,
                        text(&exif_jpeg, "FujiFilm:FilmMode"),
                        |s| colour::film_mode_matches(family, s),
                    ),
                    row(
                        "white balance",
                        "Auto (the fitted class)",
                        context_wb.clone(),
                        |s| s == "Auto",
                    ),
                    row("converter firmware", "recorded", firmware.clone(), |_| true),
                ];
                let rows_ok = rows.iter().all(|r| r["ok"] == json!(true));
                auto_entry = Some(colour_entry(
                    pins,
                    &jpeg_path,
                    &jpeg_bytes,
                    firmware.as_deref(),
                    rows,
                    rows_ok,
                    score_patches(pins, &context, &colour_items),
                    "settings differ from the colour frame's; see the rows",
                ));
            }
        }
        frames_out.push(json!({
            "label": frame.label,
            "files": {"raw": raw_path.display().to_string(), "jpeg": jpeg_path.display().to_string(),
                      "raw_sha256": sha256(&raw_bytes), "jpeg_sha256": sha256(&jpeg_bytes)},
            "settings": settings(&frame.label, &exif_jpeg, &exif_raw, (frame.label != "0").then_some(&exif0), space_name, (codes.width, codes.height)),
            "exposure": {"shutter_s": number(&exif_jpeg, "ExifIFD:ExposureTime"),
                         "aperture": number(&exif_jpeg, "ExifIFD:FNumber"),
                         "iso": number(&exif_jpeg, "ExifIFD:ISO")},
            "jpeg_file": {"width": codes.width, "height": codes.height,
                          "orientation": text(&exif_jpeg, "IFD0:Orientation"),
                          "color_space": space_name,
                          "color_space_source": if jpeg.space_assumed { "assumed: no EXIF, ICC or Adobe marker" } else { "EXIF ColorSpace or ICC profile (looklab-prep)" },
                          "icc_description": icc, "subsampling": subsampling, "quant_tables": tables,
                          "quant_table_order": "zigzag, as stored"},
            "raw_file": {"cfa": format!("{} {}x{}", if cfa.tile == 6 { "X-Trans" } else { "Bayer" }, cfa.cfa().width, cfa.cfa().height),
                         "planes": cfa.plane_names, "black_level": black_planes,
                         "black_source": format!("rawler {} black level ({} value(s), {}x{} tile), indexed from the {}",
                             cfa.image.make, cfa.black.len(), cfa.black_dims.0, cfa.black_dims.1,
                             if cfa.black_from_active_area { "active area" } else { "sensor origin" }),
                         "white_level": white_level, "as_shot_wb": decoded.as_shot_wb,
                         "compression": text(&exif_raw, "RAF:RAFCompression"),
                         "active_area_origin": [cfa.crop.0, cfa.crop.1],
                         "raf_crop_top_left": text(&exif_raw, "RAF:RawImageCropTopLeft")},
            "registration": registration,
            "patches": patches_out,
        }));
    }
    let colour_renders = match (&args.renders, auto_entry) {
        (Some(_), Some(_)) => unreachable!("rejected before reading frames"),
        (Some(path), None) => score_renders(
            path,
            &Frame0 {
                patches: geometry
                    .iter()
                    .filter(|g| g.status == "ok")
                    .map(|g| (g.spec.id.clone(), g.spec.kind.clone(), g.inner))
                    .collect(),
                cameras: &frame0_cameras,
                exif: &exif0,
                camera_model: &camera_model,
                jpeg_size: mapping.jpeg_size,
            },
        )?,
        (None, Some(entry)) => json!({
            "available": true,
            "source": format!("frame {AUTO_FRAME}"),
            "definitions": colour::definitions(),
            "renders": [entry],
        }),
        (None, None) => {
            json!({"available": false, "reason": format!("no --renders given and no {AUTO_FRAME} frame with pins")})
        }
    };
    let wb_offset_look = match &pins {
        Some(pins) => json!({"available": true, "fitted": pins.wb_offsets(), "frames": wb_looks}),
        None => json!({"available": false, "reason": "no --pins given"}),
    };

    let pins_json = match &pins {
        Some(pins) => pins.describe(),
        None => {
            json!({"available": false, "reason": "no --pins given", "body": Value::Null, "realization": Value::Null,
                       "look": Value::Null, "k": Value::Null, "source": Value::Null, "hashes": {}})
        }
    };
    let k_pinned = pins.as_ref().map(|p| p.k());
    let floor = |k: f64| 255.0 * RgbSpace::Srgb.encode(k * (1.0 - libm::tanh(1.0)));
    let (git_rev, dirty) = git_state();
    let readout = json!({
        "schema": SCHEMA,
        "tool": {"git_rev": git_rev, "dirty": dirty, "alignment": {
            "central_correlation": aligned.alignment().central_correlation,
            "residual_reduced_px": aligned.alignment().residual_px,
            "scale": [aligned.alignment().scale, aligned.alignment().scale_y],
            "rotation_rad": aligned.alignment().rotation_rad,
            "k1": aligned.alignment().k1, "k2": aligned.alignment().k2}},
        "mid_grey": spec.mid_grey,
        "pins": pins_json,
        "floor": {"k_pinned": k_pinned, "code_at_k_pinned": k_pinned.map(floor),
                  "k_reference": 0.005, "code_at_k_reference": floor(0.005)},
        "frames": frames_out,
        "colour_renders": colour_renders,
        "wb_offset_look": wb_offset_look,
        "black_adjust": match &black_adjust {
            Some(adjust) => json!({
                "source": "cap frame, plane means pooled over the patch sites, plus any --cap-black-offset; subtracted from every lit frame's plane means",
                "dn": cfa0.plane_names.iter().zip(adjust).map(|(name, v)| (name.to_string(), json!(v))).collect::<serde_json::Map<_, _>>(),
                "offset": args.cap_black_offset,
            }),
            None => Value::Null,
        },
    });
    if let Some(parent) = args.out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&args.out, serde_json::to_vec_pretty(&readout)?)?;
    if let Some(path) = &args.overlay {
        let codes = Codes::decode(&jpeg0_bytes)?;
        let rects: Vec<([u32; 4], [u32; 4])> =
            geometry.iter().map(|g| (g.spec.rect, g.inner)).collect();
        write_overlay(path, &codes, &rects)?;
    }
    println!("wrote {}", args.out.display());
    Ok(())
}

fn git_state() -> (String, bool) {
    let rev = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    let dirty = Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
        .is_ok_and(|o| !o.stdout.is_empty());
    (rev, dirty)
}

/// Downscaled 0 EV JPEG with each full patch rectangle in yellow and its inner rectangle in red.
fn write_overlay(path: &Path, codes: &Codes, rects: &[([u32; 4], [u32; 4])]) -> Result<()> {
    let factor = codes.width.div_ceil(1600).max(1);
    let (w, h) = (codes.width / factor, codes.height / factor);
    let mut data = vec![0u8; (w * h * 3) as usize];
    for y in 0..h {
        for x in 0..w {
            let src = ((y * factor) as usize * codes.width as usize + (x * factor) as usize) * 3;
            let dst = (y * w + x) as usize * 3;
            data[dst..dst + 3].copy_from_slice(&codes.data[src..src + 3]);
        }
    }
    let mut draw = |r: [u32; 4], colour: [u8; 3]| {
        let [x0, y0, x1, y1] = r.map(|v| v / factor);
        for x in x0..x1.min(w) {
            for y in [y0, y1.saturating_sub(1)] {
                if y < h {
                    let i = (y * w + x) as usize * 3;
                    data[i..i + 3].copy_from_slice(&colour);
                }
            }
        }
        for y in y0..y1.min(h) {
            for x in [x0, x1.saturating_sub(1)] {
                if x < w {
                    let i = (y * w + x) as usize * 3;
                    data[i..i + 3].copy_from_slice(&colour);
                }
            }
        }
    };
    for (full, inner) in rects {
        draw(*full, [255, 220, 0]);
        draw(*inner, [255, 0, 0]);
    }
    let file = std::fs::File::create(path)?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&data)?;
    Ok(())
}
