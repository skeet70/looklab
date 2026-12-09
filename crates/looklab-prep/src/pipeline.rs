// SPDX-License-Identifier: AGPL-3.0-or-later
//! End-to-end preparation: decode, orient, align, mask, sample, shuffle, [docs/03 §2.1](../../../docs/03-data-model.md). One re-render group shares a single pixel set, shuffle and `in_rgb` column.

use looklab_color::linalg::Mat3;
use looklab_meta::{
    ParsedMetadata, RemovedField, RemovedFields, SanitizedMetadata, WhiteBalanceMultipliers, parse,
    sanitize,
};
use looklab_raw::{DecodedRaw, RawDecoder, RawlerDecoder};
use looklab_samples::{
    InputSpace, OutputSpace, PrepParamsHash, PrepVersion, PriorTransformVersion, RerenderGroupId,
    SampleFlags, SampleHeader, SampleSet,
};
use rand_chacha::rand_core::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::align::{AlignParams, Alignment, align, align_with_pixel_pitch};
use crate::chart::ChartRegion;
use crate::error::PrepError;
use crate::geom::Point;
use crate::image::{Image3, LinearPixels, orientation_size, orientation_source};
use crate::jpeg::{DecodedJpeg, JpegPixels, JpegPlane, decode_jpeg_plane};
use crate::mask::{Mask, MaskOptions, build_mask};
use crate::sample::{PixelSelection, SampleParams, select_pixels};
use crate::seed::SamplingSeed;

/// Registered preparation version id, [docs/03 §2.2](../../../docs/03-data-model.md).
pub const PREP_VERSION: u32 = 4;

const DEFAULT_DOWNSAMPLE_MAX_PIXELS: u32 = 1_500_000;

/// RAW channels at or above this fraction of white are clipped.
const RAW_CLIP_LEVEL: f32 = 0.98;

/// Integration points per axis when averaging the JPEG over a sample's footprint.
const JPEG_FOOTPRINT_TAPS: u32 = 3;

/// The sample footprint's tap offsets, shared by sampling and the overlap mask.
fn jpeg_taps() -> [(f64, f64); 9] {
    let taps = f64::from(JPEG_FOOTPRINT_TAPS);
    let mut out = [(0.0, 0.0); 9];
    let mut index = 0;
    for ty in 0..JPEG_FOOTPRINT_TAPS {
        for tx in 0..JPEG_FOOTPRINT_TAPS {
            out[index] = (
                (f64::from(tx) + 0.5) / taps - 0.5,
                (f64::from(ty) + 0.5) / taps - 0.5,
            );
            index += 1;
        }
    }
    out
}

/// Camera-to-XYZ for white-balanced linear camera RGB, with the CCT and the
/// version of the body input transform it came from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PriorTransform {
    xyz_from_camera: Mat3,
    cct_k: f64,
    version: PriorTransformVersion,
}

impl PriorTransform {
    pub fn new(xyz_from_camera: Mat3, cct_k: f64, version: PriorTransformVersion) -> Self {
        Self {
            xyz_from_camera,
            cct_k,
            version,
        }
    }

    /// CCT unknown (zero in the header).
    pub fn from_matrix(xyz_from_camera: Mat3, version: PriorTransformVersion) -> Self {
        Self::new(xyz_from_camera, 0.0, version)
    }

    /// Camera-to-XYZ at the as-shot neutral through the file's DNG profile, for white-balanced RGB ([DNG 1.6 chapter 6](https://www.adobe.com/go/dng_spec)).
    pub fn from_camera_matrices(
        matrices: &looklab_raw::ColorMatrices,
        as_shot_wb: [f64; 3],
        version: PriorTransformVersion,
    ) -> Result<Self, PrepError> {
        use looklab_color::dng::{CalibrationMatrix, DngColorSpec, calibration_temperature};

        if !as_shot_wb
            .iter()
            .all(|value| value.is_finite() && *value > 0.0)
        {
            return Err(PrepError::InvalidWbMultipliers);
        }
        let mut color = Vec::new();
        for camera in matrices.matrices() {
            if let Some(cct) = calibration_temperature(camera.illuminant.code())
                && let Some(entry) = CalibrationMatrix::new(cct, camera.xyz_to_camera)
            {
                color.push(entry);
            }
        }
        let mut forward = Vec::new();
        for camera in matrices.forward_matrices() {
            if let Some(cct) = calibration_temperature(camera.illuminant.code())
                && let Some(entry) = CalibrationMatrix::new(cct, camera.camera_to_xyz)
            {
                forward.push(entry);
            }
        }
        let spec = DngColorSpec::new(color, forward).map_err(|_| PrepError::PriorTransform)?;
        let neutral = [1.0 / as_shot_wb[0], 1.0, 1.0 / as_shot_wb[2]];
        let d65 = spec
            .from_neutral(neutral)
            .map_err(|_| PrepError::PriorTransform)?;
        let balance = Mat3::diag([
            1.0 / as_shot_wb[0],
            1.0 / as_shot_wb[1],
            1.0 / as_shot_wb[2],
        ]);
        Ok(Self::new(d65.matrix.mul(&balance), d65.cct, version))
    }

    pub fn matrix(&self) -> &Mat3 {
        &self.xyz_from_camera
    }

    pub fn cct_k(&self) -> f64 {
        self.cct_k
    }

    pub fn version(&self) -> PriorTransformVersion {
        self.version
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PrepParams {
    pub align: AlignParams,
    pub sample: SampleParams,
    pub mask: MaskOptions,
    /// Area-average target of step 4.
    pub downsample_max_pixels: u32,
}

impl Default for PrepParams {
    fn default() -> Self {
        Self {
            align: AlignParams::default(),
            sample: SampleParams::default(),
            mask: MaskOptions::default(),
            downsample_max_pixels: DEFAULT_DOWNSAMPLE_MAX_PIXELS,
        }
    }
}

impl PrepParams {
    /// SHA-256 over the canonical postcard encoding.
    pub fn hash(&self) -> Result<PrepParamsHash, PrepError> {
        let encoded = postcard::to_allocvec(self)?;
        let digest = Sha256::digest(&encoded);
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(digest.as_slice());
        Ok(PrepParamsHash::new(bytes))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PreparedImage {
    pub samples: SampleSet,
    pub sanitized: SanitizedMetadata,
    pub removed: Vec<RemovedField>,
    pub alignment: AlignmentQuality,
}

/// Alignment quality of one prepared member.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AlignmentQuality {
    pub correlation: f64,
    /// Median block shift in original RAW pixels.
    pub residual_px: f64,
}

impl From<&Alignment> for AlignmentQuality {
    fn from(alignment: &Alignment) -> Self {
        Self {
            correlation: alignment.central_correlation,
            residual_px: alignment.residual_px,
        }
    }
}

/// A RAW after orientation, alignment and the fitted radial gain.
#[derive(Clone, Debug, PartialEq)]
pub struct AlignedRaw {
    image: Image3,
    alignment: Alignment,
}

impl AlignedRaw {
    /// White-balanced linear camera RGB.
    pub fn image(&self) -> &Image3 {
        &self.image
    }

    pub fn alignment(&self) -> &Alignment {
        &self.alignment
    }

    pub fn size(&self) -> (u32, u32) {
        (self.image.width, self.image.height)
    }
}

/// Decodes, orients, aligns and gain-corrects the RAW side of a pair.
pub fn prepare_aligned_raw(
    raw: &DecodedRaw,
    reference: &DecodedJpeg,
    params: &PrepParams,
) -> Result<AlignedRaw, PrepError> {
    let orientation = meta_orientation(raw.orientation);
    let raw_image = raw_linear_image(raw, orientation)?;
    let alignment = align(&raw_image, reference, &params.align)?;
    Ok(AlignedRaw {
        image: apply_gain(raw_image, &alignment),
        alignment,
    })
}

/// Prepares one RAW/JPEG pair from file bytes.
pub fn prepare_pair(
    raw_bytes: &[u8],
    jpeg_bytes: &[u8],
    prior: &PriorTransform,
    seed: SamplingSeed,
    params: &PrepParams,
) -> Result<PreparedImage, PrepError> {
    let mut prepared = prepare_group(raw_bytes, &[jpeg_bytes], prior, seed, params)?;
    prepared.pop().ok_or(PrepError::NoJpeg)
}

/// Prepares one RAW/JPEG pair, excluding `chart` from density sampling.
pub fn prepare_pair_with_chart(
    raw_bytes: &[u8],
    jpeg_bytes: &[u8],
    prior: &PriorTransform,
    seed: SamplingSeed,
    params: &PrepParams,
    chart: Option<&ChartRegion>,
) -> Result<PreparedImage, PrepError> {
    let mut prepared = prepare_group_chart(raw_bytes, &[jpeg_bytes], prior, seed, params, chart)?;
    prepared.pop().ok_or(PrepError::NoJpeg)
}

/// Prepares one RAW and every JPEG rendered from it.
pub fn prepare_group(
    raw_bytes: &[u8],
    jpegs: &[&[u8]],
    prior: &PriorTransform,
    seed: SamplingSeed,
    params: &PrepParams,
) -> Result<Vec<PreparedImage>, PrepError> {
    prepare_group_chart(raw_bytes, jpegs, prior, seed, params, None)
}

/// Prepares one decoded RAW and every JPEG rendered from it.
pub fn prepare_group_with_decoded_raw(
    raw_bytes: &[u8],
    decoded: DecodedRaw,
    jpegs: &[&[u8]],
    prior: &PriorTransform,
    seed: SamplingSeed,
    params: &PrepParams,
) -> Result<Vec<PreparedImage>, PrepError> {
    if jpegs.is_empty() {
        return Err(PrepError::NoJpeg);
    }
    let metadata: ParsedMetadata = parse(raw_bytes)?;
    prepare_group_images(&metadata, decoded, jpegs, prior, seed, params, None)
}

fn prepare_group_chart(
    raw_bytes: &[u8],
    jpegs: &[&[u8]],
    prior: &PriorTransform,
    seed: SamplingSeed,
    params: &PrepParams,
    chart: Option<&ChartRegion>,
) -> Result<Vec<PreparedImage>, PrepError> {
    if jpegs.is_empty() {
        return Err(PrepError::NoJpeg);
    }
    let metadata: ParsedMetadata = parse(raw_bytes)?;
    let decoded = RawlerDecoder.decode(raw_bytes)?;
    prepare_group_images(&metadata, decoded, jpegs, prior, seed, params, chart)
}

fn prepare_group_images(
    metadata: &ParsedMetadata,
    decoded: DecodedRaw,
    jpegs: &[&[u8]],
    prior: &PriorTransform,
    seed: SamplingSeed,
    params: &PrepParams,
    chart: Option<&ChartRegion>,
) -> Result<Vec<PreparedImage>, PrepError> {
    if jpegs.is_empty() {
        return Err(PrepError::NoJpeg);
    }
    let prepared_raw = prepare_raw(decoded, params)?;
    let (mut raw_sanitized, raw_removed) = sanitize(metadata);
    raw_sanitized.set_as_shot_wb(white_balance(prepared_raw.wb));
    let exposure_hint = exposure_hint_ev(metadata);

    let mut members = Vec::with_capacity(jpegs.len());
    for bytes in jpegs {
        members.push(decode_group_jpeg(bytes)?);
    }
    let planes: Vec<&JpegPlane> = members.iter().map(|member| &member.plane).collect();
    let shared = prepare_selection(
        prepared_raw,
        &planes,
        prior,
        GroupOptions {
            exposure_hint_ev: exposure_hint,
            members: jpegs.len(),
            chart,
        },
        seed,
        params,
    )?;
    let mut images = Vec::with_capacity(members.len());
    for (index, member) in members.into_iter().enumerate() {
        let frame = if index == 0 {
            AlignmentFrame::Raw
        } else {
            AlignmentFrame::Downsampled
        };
        images.push(prepared_image(
            &shared,
            member.plane,
            member.rendering,
            &raw_sanitized,
            &raw_removed,
            &shared.alignments[index],
            frame,
        )?);
    }
    Ok(images)
}

/// The first pass of a re-render group. Only the shared RAW grid, accumulated
/// overlap mask and compact member records survive each JPEG observation.
pub struct StreamingGroup {
    pending: PendingSelection,
    raw_sanitized: SanitizedMetadata,
    raw_removed: RemovedFields,
    prior: PriorTransform,
    seed: SamplingSeed,
    params: PrepParams,
    members: usize,
    attempted: usize,
    exposure_hint_ev: f32,
    fingerprints: Vec<[u8; 32]>,
}

impl StreamingGroup {
    /// Align the reference JPEG to the full RAW and release both full frames.
    pub fn begin(
        raw_bytes: &[u8],
        decoded: DecodedRaw,
        first_jpeg: &[u8],
        prior: &PriorTransform,
        seed: SamplingSeed,
        params: &PrepParams,
        members: usize,
    ) -> Result<Self, PrepError> {
        if members == 0 {
            return Err(PrepError::NoJpeg);
        }
        let metadata = parse(raw_bytes)?;
        let prepared = prepare_raw(decoded, params)?;
        let (mut raw_sanitized, raw_removed) = sanitize(&metadata);
        raw_sanitized.set_as_shot_wb(white_balance(prepared.wb));
        let exposure_hint_ev = exposure_hint_ev(&metadata);
        let (first, _) = decode_group_plane(first_jpeg)?;
        let pending = PendingSelection::begin(prepared, &first, params)?;
        drop(first);
        Ok(Self {
            pending,
            raw_sanitized,
            raw_removed,
            prior: *prior,
            seed,
            params: params.clone(),
            members,
            attempted: 1,
            exposure_hint_ev,
            fingerprints: vec![Sha256::digest(first_jpeg).into()],
        })
    }

    /// Observe the next JPEG in group order. An alignment rejection counts
    /// as an attempt but leaves the shared mask and accepted members unchanged.
    pub fn observe(&mut self, jpeg: &[u8]) -> Result<Option<PrepError>, PrepError> {
        if self.attempted == self.members {
            return Err(PrepError::GroupMemberCount {
                expected: self.members,
                observed: self.attempted + 1,
            });
        }
        let (member, _) = decode_group_plane(jpeg)?;
        match self.pending.observe(&member, &self.params) {
            Ok(()) => {
                self.fingerprints.push(Sha256::digest(jpeg).into());
                self.attempted += 1;
                Ok(None)
            }
            Err(error @ (PrepError::AlignNoOverlap | PrepError::AlignLowCorrelation { .. })) => {
                self.attempted += 1;
                Ok(Some(error))
            }
            Err(error) => Err(error),
        }
    }

    /// Choose the shared shuffled sample set only after every member has
    /// been attempted, using the common overlap of accepted members alone.
    pub fn finish(self) -> Result<StreamingSelection, PrepError> {
        if self.attempted != self.members {
            return Err(PrepError::GroupMemberCount {
                expected: self.members,
                observed: self.attempted,
            });
        }
        let shared = self.pending.finish(
            &self.prior,
            GroupOptions {
                exposure_hint_ev: self.exposure_hint_ev,
                members: self.fingerprints.len(),
                chart: None,
            },
            self.seed,
            &self.params,
        )?;
        Ok(StreamingSelection {
            shared,
            raw_sanitized: self.raw_sanitized,
            raw_removed: self.raw_removed,
            fingerprints: self.fingerprints,
        })
    }
}

/// The second pass. Sample one JPEG at a time against the frozen common
/// selection. Fingerprints bind each read to its observed bytes and remain
/// private to this module, as do the selected coordinates.
pub struct StreamingSelection {
    shared: SelectionState,
    raw_sanitized: SanitizedMetadata,
    raw_removed: RemovedFields,
    fingerprints: Vec<[u8; 32]>,
}

impl StreamingSelection {
    pub fn sample(&self, index: usize, jpeg: &[u8]) -> Result<PreparedImage, PrepError> {
        let expected = self
            .fingerprints
            .get(index)
            .ok_or(PrepError::GroupMemberIndex { index })?;
        let fingerprint: [u8; 32] = Sha256::digest(jpeg).into();
        if *expected != fingerprint {
            return Err(PrepError::GroupMemberChanged { index });
        }
        let member = decode_group_jpeg(jpeg)?;
        let frame = if index == 0 {
            AlignmentFrame::Raw
        } else {
            AlignmentFrame::Downsampled
        };
        prepared_image(
            &self.shared,
            member.plane,
            member.rendering,
            &self.raw_sanitized,
            &self.raw_removed,
            &self.shared.alignments[index],
            frame,
        )
    }
}

struct GroupJpeg {
    plane: JpegPlane,
    rendering: Option<(SanitizedMetadata, RemovedFields)>,
}

fn decode_group_jpeg(bytes: &[u8]) -> Result<GroupJpeg, PrepError> {
    let (plane, parsed) = decode_group_plane(bytes)?;
    let rendering = parsed.as_ref().map(sanitize);
    Ok(GroupJpeg { plane, rendering })
}

fn decode_group_plane(bytes: &[u8]) -> Result<(JpegPlane, Option<ParsedMetadata>), PrepError> {
    let mut plane = decode_jpeg_plane(bytes)?;
    let parsed = looklab_meta::parse_jpeg(bytes).ok();
    if let Some(orientation) = parsed.as_ref().and_then(|parsed| parsed.exif.orientation) {
        plane = plane.orient(orientation);
    }
    Ok((plane, parsed))
}

fn prepared_image<J: JpegPixels>(
    shared: &SelectionState,
    jpeg: J,
    rendering: Option<(SanitizedMetadata, RemovedFields)>,
    raw_sanitized: &SanitizedMetadata,
    raw_removed: &RemovedFields,
    alignment: &Alignment,
    frame: AlignmentFrame,
) -> Result<PreparedImage, PrepError> {
    let samples = sample_member(shared, &jpeg, alignment, frame)?;
    let sanitized = match &rendering {
        Some((jpeg_sanitized, _)) => merge_rendering(raw_sanitized, jpeg_sanitized),
        None => {
            let mut sanitized = raw_sanitized.clone();
            if let Some(look) = sanitized.look.as_mut() {
                // Priority describes this JPEG's processing, never the RAW's capture settings.
                look.dr_priority = None;
            }
            sanitized
        }
    };
    let removed = removed_union(raw_removed, rendering.as_ref().map(|(_, removed)| removed));
    Ok(PreparedImage {
        samples,
        sanitized,
        removed,
        alignment: AlignmentQuality::from(alignment),
    })
}

pub fn prepare_pair_decoded(
    raw: &DecodedRaw,
    jpeg: &DecodedJpeg,
    prior: &PriorTransform,
    seed: SamplingSeed,
    params: &PrepParams,
) -> Result<SampleSet, PrepError> {
    let mut sets = prepare_decoded(raw, &[jpeg], prior, seed, params)?;
    sets.pop().ok_or(PrepError::NoJpeg)
}

/// Prepares one RAW and its decoded JPEGs, with no metadata.
pub fn prepare_decoded(
    raw: &DecodedRaw,
    jpegs: &[&DecodedJpeg],
    prior: &PriorTransform,
    seed: SamplingSeed,
    params: &PrepParams,
) -> Result<Vec<SampleSet>, PrepError> {
    prepare_decoded_chart(raw, jpegs, prior, seed, params, None)
}

/// Prepares one RAW and its decoded JPEGs, excluding `chart` from density
/// sampling.
pub fn prepare_decoded_with_chart(
    raw: &DecodedRaw,
    jpegs: &[&DecodedJpeg],
    prior: &PriorTransform,
    seed: SamplingSeed,
    params: &PrepParams,
    chart: Option<&ChartRegion>,
) -> Result<Vec<SampleSet>, PrepError> {
    prepare_decoded_chart(raw, jpegs, prior, seed, params, chart)
}

fn prepare_decoded_chart(
    raw: &DecodedRaw,
    jpegs: &[&DecodedJpeg],
    prior: &PriorTransform,
    seed: SamplingSeed,
    params: &PrepParams,
    chart: Option<&ChartRegion>,
) -> Result<Vec<SampleSet>, PrepError> {
    if jpegs.is_empty() {
        return Err(PrepError::NoJpeg);
    }
    let shared = prepare_selection(
        // The caller keeps this decode.
        prepare_raw(raw.clone(), params)?,
        jpegs,
        prior,
        GroupOptions {
            exposure_hint_ev: 0.0,
            members: jpegs.len(),
            chart,
        },
        seed,
        params,
    )?;
    jpegs
        .iter()
        .enumerate()
        .map(|(index, jpeg)| {
            let frame = if index == 0 {
                AlignmentFrame::Raw
            } else {
                AlignmentFrame::Downsampled
            };
            sample_member(&shared, *jpeg, &shared.alignments[index], frame)
        })
        .collect()
}

/// RAW capture fields with the JPEG's rendering fields.
fn merge_rendering(raw: &SanitizedMetadata, jpeg: &SanitizedMetadata) -> SanitizedMetadata {
    let mut merged = raw.clone();
    merged.look = jpeg.look.clone();
    merged.software = jpeg.software.clone();
    if jpeg.firmware.is_some() {
        merged.firmware.clone_from(&jpeg.firmware);
    }
    merged.render_tag = jpeg.render_tag.clone();
    merged.render_tag_malformed = jpeg.render_tag_malformed;
    if merged.make.is_none() {
        merged.make = jpeg.make.clone();
    }
    if merged.model.is_none() {
        merged.model = jpeg.model.clone();
    }
    merged
}

fn removed_union(raw: &RemovedFields, jpeg: Option<&RemovedFields>) -> Vec<RemovedField> {
    let mut removed: Vec<RemovedField> = raw.iter().collect();
    if let Some(jpeg) = jpeg {
        for field in jpeg.iter() {
            if !removed.contains(&field) {
                removed.push(field);
            }
        }
    }
    removed
}

fn meta_orientation(orientation: looklab_raw::Orientation) -> looklab_meta::Orientation {
    match orientation {
        looklab_raw::Orientation::Normal => looklab_meta::Orientation::Normal,
        looklab_raw::Orientation::HorizontalFlip => looklab_meta::Orientation::FlipHorizontal,
        looklab_raw::Orientation::Rotate180 => looklab_meta::Orientation::Rotate180,
        looklab_raw::Orientation::VerticalFlip => looklab_meta::Orientation::FlipVertical,
        looklab_raw::Orientation::Transpose => looklab_meta::Orientation::Transpose,
        looklab_raw::Orientation::Rotate90 => looklab_meta::Orientation::Rotate90Clockwise,
        looklab_raw::Orientation::Transverse => looklab_meta::Orientation::Transverse,
        looklab_raw::Orientation::Rotate270 => looklab_meta::Orientation::Rotate270Clockwise,
    }
}

/// White-balanced linear RGB in sensor order, read through the EXIF orientation.
struct LinearRgb {
    sensor_width: u32,
    sensor_height: u32,
    width: u32,
    height: u32,
    orientation: looklab_meta::Orientation,
    data: Vec<f32>,
}

impl LinearRgb {
    /// White-balances `raw`'s RGB buffer in place.
    fn white_balanced(
        raw: DecodedRaw,
        sensor_width: u32,
        sensor_height: u32,
        orientation: looklab_meta::Orientation,
    ) -> Self {
        let DecodedRaw {
            mut rgb,
            as_shot_wb,
            ..
        } = raw;
        for (index, value) in rgb.iter_mut().enumerate() {
            *value = wb_channel(*value, as_shot_wb[index % 3]);
        }
        let (width, height) = orientation_size(sensor_width, sensor_height, orientation);
        Self {
            sensor_width,
            sensor_height,
            width,
            height,
            orientation,
            data: rgb,
        }
    }

    fn pixel(&self, x: u32, y: u32) -> Option<[f32; 3]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let (source_x, source_y) = orientation_source(
            x,
            y,
            self.sensor_width - 1,
            self.sensor_height - 1,
            self.orientation,
        );
        let base = (source_y as usize * self.sensor_width as usize + source_x as usize) * 3;
        let channels = self.data.get(base..base + 3)?;
        Some([channels[0], channels[1], channels[2]])
    }
}

impl LinearPixels for LinearRgb {
    fn width(&self) -> u32 {
        self.width
    }

    fn height(&self) -> u32 {
        self.height
    }

    fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    fn pixel(&self, x: u32, y: u32) -> Option<[f32; 3]> {
        LinearRgb::pixel(self, x, y)
    }
}

/// White-balanced linear RGB with the alignment's radial gain applied per read.
struct GainedRaw<'a> {
    image: &'a LinearRgb,
    alignment: &'a Alignment,
}

impl LinearPixels for GainedRaw<'_> {
    fn width(&self) -> u32 {
        self.image.width
    }

    fn height(&self) -> u32 {
        self.image.height
    }

    fn pixel(&self, x: u32, y: u32) -> Option<[f32; 3]> {
        let rgb = self.image.pixel(x, y)?;
        let gain = pixel_gain(self.alignment, self.image.width, self.image.height, x, y);
        Some(rgb.map(|channel| channel * gain))
    }
}

/// Validates the frame's RGB length and non-zero size.
fn sensor_dimensions(width: usize, height: usize, rgb_len: usize) -> Result<(u32, u32), PrepError> {
    let width = u32::try_from(width).map_err(|_| PrepError::InvalidParams {
        field: "raw_dimensions",
    })?;
    let height = u32::try_from(height).map_err(|_| PrepError::InvalidParams {
        field: "raw_dimensions",
    })?;
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or(PrepError::InvalidParams {
            field: "raw_dimensions",
        })?;
    if rgb_len < pixels.saturating_mul(3) {
        return Err(PrepError::InvalidParams {
            field: "raw_rgb_len",
        });
    }
    if width == 0 || height == 0 {
        return Err(PrepError::ImageEmpty);
    }
    Ok((width, height))
}

struct PreparedRaw {
    image: LinearRgb,
    clipped_flags: Vec<bool>,
    wb: [f64; 3],
}

fn prepare_raw(raw: DecodedRaw, params: &PrepParams) -> Result<PreparedRaw, PrepError> {
    params.sample.validate()?;
    let wb = raw.as_shot_wb;
    for multiplier in wb {
        if !(multiplier.is_finite()
            && (f64::from(looklab_samples::MIN_WB_MULTIPLIER)
                ..=f64::from(looklab_samples::MAX_WB_MULTIPLIER))
                .contains(&multiplier))
        {
            return Err(PrepError::InvalidWbMultipliers);
        }
    }
    let (sensor_width, sensor_height) = sensor_dimensions(raw.width, raw.height, raw.rgb.len())?;
    let orientation = meta_orientation(raw.orientation);
    let clipped_flags: Vec<bool> = {
        let clipped = ClipMask {
            raw: &raw,
            orientation,
        }
        .downsample_area(params.downsample_max_pixels);
        clipped.data.iter().map(|px| px[0] > 0.0).collect()
    };
    Ok(PreparedRaw {
        image: LinearRgb::white_balanced(raw, sensor_width, sensor_height, orientation),
        clipped_flags,
        wb,
    })
}

struct SelectionState {
    downsampled_width: u32,
    downsampled_height: u32,
    selection: PixelSelection,
    in_rgb: Vec<[f32; 3]>,
    scale_x: f64,
    scale_y: f64,
    raw_width: u32,
    raw_height: u32,
    header_base: SampleHeader,
    alignments: Vec<Alignment>,
}

struct GroupOptions<'a> {
    exposure_hint_ev: f32,
    members: usize,
    chart: Option<&'a ChartRegion>,
}

fn prepare_selection<J: JpegPixels + ?Sized>(
    prepared_raw: PreparedRaw,
    members: &[&J],
    prior: &PriorTransform,
    options: GroupOptions<'_>,
    seed: SamplingSeed,
    params: &PrepParams,
) -> Result<SelectionState, PrepError> {
    let reference = *members.first().ok_or(PrepError::NoJpeg)?;
    let mut pending = PendingSelection::begin(prepared_raw, reference, params)?;
    for (index, member) in members[1..].iter().enumerate() {
        pending
            .observe(*member, params)
            .map_err(|source| PrepError::MemberAlignment {
                index: index + 2,
                message: source.to_string(),
            })?;
    }
    if let Some(region) = options.chart {
        pending.mask.exclude_region(&chart_exclusion(
            region,
            &pending.alignments[0],
            reference.width(),
            reference.height(),
            &pending.downsampled,
            pending.raw_width,
            pending.raw_height,
        )?);
    }
    pending.finish(prior, options, seed, params)
}

struct PendingSelection {
    downsampled: Image3,
    mask: Mask,
    scale_x: f64,
    scale_y: f64,
    raw_width: u32,
    raw_height: u32,
    wb: [f64; 3],
    output_space: OutputSpace,
    alignments: Vec<Alignment>,
}

impl PendingSelection {
    fn begin<J: JpegPixels + ?Sized>(
        prepared_raw: PreparedRaw,
        reference: &J,
        params: &PrepParams,
    ) -> Result<Self, PrepError> {
        let PreparedRaw {
            image: raw_image,
            clipped_flags,
            wb,
        } = prepared_raw;
        let raw_width = raw_image.width;
        let raw_height = raw_image.height;

        let alignment = align(&raw_image, reference, &params.align)?;
        let downsampled = GainedRaw {
            image: &raw_image,
            alignment: &alignment,
        }
        .downsample_area(params.downsample_max_pixels);
        drop(raw_image);
        debug_assert_eq!(clipped_flags.len(), downsampled.data.len());
        let scale_x = f64::from(raw_width) / f64::from(downsampled.width);
        let scale_y = f64::from(raw_height) / f64::from(downsampled.height);
        let mut mask = build_mask(&downsampled, &params.mask);
        mask.exclude_clipped(&clipped_flags);
        mask.exclude_outside(&jpeg_overlap(
            &alignment,
            reference.width(),
            reference.height(),
            &downsampled,
            raw_width,
            raw_height,
            AlignmentFrame::Raw,
        ));
        Ok(Self {
            downsampled,
            mask,
            scale_x,
            scale_y,
            raw_width,
            raw_height,
            wb,
            output_space: reference.space(),
            alignments: vec![alignment],
        })
    }

    fn observe<J: JpegPixels + ?Sized>(
        &mut self,
        member: &J,
        params: &PrepParams,
    ) -> Result<(), PrepError> {
        let alignment = align_with_pixel_pitch(
            &self.downsampled,
            member,
            &params.align,
            (self.scale_x, self.scale_y),
        )?;
        self.mask.exclude_outside(&jpeg_overlap(
            &alignment,
            member.width(),
            member.height(),
            &self.downsampled,
            self.raw_width,
            self.raw_height,
            AlignmentFrame::Downsampled,
        ));
        self.alignments.push(alignment);
        Ok(())
    }

    fn finish(
        self,
        prior: &PriorTransform,
        options: GroupOptions<'_>,
        seed: SamplingSeed,
        params: &PrepParams,
    ) -> Result<SelectionState, PrepError> {
        let Self {
            downsampled,
            mask,
            scale_x,
            scale_y,
            raw_width,
            raw_height,
            wb,
            output_space,
            alignments,
        } = self;

        let mut rng = seed.rng();
        let mut group_bytes = [0u8; 16];
        rng.fill_bytes(&mut group_bytes);
        let selection = select_pixels(
            &downsampled,
            &mask,
            prior.matrix(),
            &params.sample,
            &mut rng,
        )?;

        let in_rgb: Vec<[f32; 3]> = selection
            .indices()
            .iter()
            .map(|index| clamp_rgb(downsampled.data[*index]))
            .collect();
        let cct_hint_k = if prior.cct_k().is_finite() {
            prior.cct_k().clamp(0.0, 100_000.0) as f32
        } else {
            0.0
        };
        let header_base = SampleHeader {
            n: in_rgb.len() as u32,
            input_space: InputSpace::CameraRgbWbLinear,
            output_space,
            wb_multipliers: wb_multipliers(wb),
            cct_hint_k,
            exposure_hint_ev: options.exposure_hint_ev.clamp(
                -looklab_samples::MAX_EXPOSURE_HINT_EV,
                looklab_samples::MAX_EXPOSURE_HINT_EV,
            ),
            rerender_group: (options.members > 1).then(|| RerenderGroupId::new(group_bytes)),
            prep_version: PrepVersion::new(PREP_VERSION),
            prior_transform_version: prior.version(),
            prep_params_hash: prep_params_hash(params, options.chart)?,
        };

        Ok(SelectionState {
            downsampled_width: downsampled.width,
            downsampled_height: downsampled.height,
            selection,
            in_rgb,
            scale_x,
            scale_y,
            raw_width,
            raw_height,
            header_base,
            alignments,
        })
    }
}

/// Coordinate frame of a member's fitted alignment.
#[derive(Clone, Copy)]
enum AlignmentFrame {
    /// The full RAW frame, used by the reference JPEG.
    Raw,
    /// The area-downsampled RAW frame used for selection.
    Downsampled,
}

fn sample_member<J: JpegPixels>(
    shared: &SelectionState,
    jpeg: &J,
    alignment: &Alignment,
    frame: AlignmentFrame,
) -> Result<SampleSet, PrepError> {
    let mut out_rgb = Vec::with_capacity(shared.in_rgb.len());
    let mut flags = Vec::with_capacity(shared.in_rgb.len());
    for &index in shared.selection.indices() {
        let x = (index % shared.downsampled_width as usize) as f64;
        let y = (index / shared.downsampled_width as usize) as f64;
        let (center, footprint, frame_width, frame_height) = match frame {
            AlignmentFrame::Raw => {
                let x_raw = ((x + 0.5) * shared.scale_x - 0.5)
                    .clamp(0.0, f64::from(shared.raw_width) - 1.0);
                let y_raw = ((y + 0.5) * shared.scale_y - 0.5)
                    .clamp(0.0, f64::from(shared.raw_height) - 1.0);
                (
                    (x_raw, y_raw),
                    (shared.scale_x, shared.scale_y),
                    shared.raw_width,
                    shared.raw_height,
                )
            }
            AlignmentFrame::Downsampled => (
                (x, y),
                (1.0, 1.0),
                shared.downsampled_width,
                shared.downsampled_height,
            ),
        };
        let (rgb, near_clip) = jpeg_footprint(
            jpeg,
            alignment,
            center,
            footprint,
            frame_width,
            frame_height,
        )?;
        out_rgb.push(clamp_rgb(rgb));
        flags.push(if near_clip {
            SampleFlags::NEAR_CLIP_OUTPUT
        } else {
            SampleFlags::NONE
        });
    }
    let mut header = shared.header_base.clone();
    header.output_space = jpeg.space();
    Ok(SampleSet::new(
        header,
        shared.in_rgb.clone(),
        out_rgb,
        shared.selection.density_w().to_vec(),
        flags,
    )?)
}

/// SHA-256 over the parameters, plus the corners and JPEG size of the chart
/// region when one shaped the density sampling.
fn prep_params_hash(
    params: &PrepParams,
    chart: Option<&ChartRegion>,
) -> Result<PrepParamsHash, PrepError> {
    let Some(region) = chart else {
        return params.hash();
    };
    let mut encoded = postcard::to_allocvec(params)?;
    for point in region.corners() {
        encoded.extend_from_slice(&point.x.to_le_bytes());
        encoded.extend_from_slice(&point.y.to_le_bytes());
    }
    let (width, height) = region.jpeg_size();
    encoded.extend_from_slice(&width.to_le_bytes());
    encoded.extend_from_slice(&height.to_le_bytes());
    let digest = Sha256::digest(&encoded);
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(digest.as_slice());
    Ok(PrepParamsHash::new(bytes))
}

fn raw_linear_image(
    raw: &DecodedRaw,
    orientation: looklab_meta::Orientation,
) -> Result<Image3, PrepError> {
    let width = u32::try_from(raw.width).map_err(|_| PrepError::InvalidParams {
        field: "raw_dimensions",
    })?;
    let height = u32::try_from(raw.height).map_err(|_| PrepError::InvalidParams {
        field: "raw_dimensions",
    })?;
    let pixels = raw
        .width
        .checked_mul(raw.height)
        .ok_or(PrepError::InvalidParams {
            field: "raw_dimensions",
        })?;
    if raw.rgb.len() < pixels * 3 {
        return Err(PrepError::InvalidParams {
            field: "raw_rgb_len",
        });
    }
    let (out_width, out_height) = orientation_size(width, height, orientation);
    let out_pixels = usize::try_from(out_width)
        .ok()
        .and_then(|w| {
            usize::try_from(out_height)
                .ok()
                .and_then(|h| w.checked_mul(h))
        })
        .ok_or(PrepError::InvalidParams {
            field: "raw_dimensions",
        })?;
    let mut data = Vec::with_capacity(out_pixels);
    for y in 0..out_height {
        for x in 0..out_width {
            let (source_x, source_y) = orientation_source(x, y, width - 1, height - 1, orientation);
            let base = (source_y as usize * width as usize + source_x as usize) * 3;
            data.push([
                wb_channel(raw.rgb[base], raw.as_shot_wb[0]),
                wb_channel(raw.rgb[base + 1], raw.as_shot_wb[1]),
                wb_channel(raw.rgb[base + 2], raw.as_shot_wb[2]),
            ]);
        }
    }
    Image3::new(out_width, out_height, data)
}

/// A pixel is clipped when any channel is at least [`RAW_CLIP_LEVEL`], before white balance.
struct ClipMask<'a> {
    raw: &'a DecodedRaw,
    orientation: looklab_meta::Orientation,
}

impl LinearPixels for ClipMask<'_> {
    fn width(&self) -> u32 {
        let width = u32::try_from(self.raw.width).expect("validated by prepare_raw");
        let height = u32::try_from(self.raw.height).expect("validated by prepare_raw");
        orientation_size(width, height, self.orientation).0
    }

    fn height(&self) -> u32 {
        let width = u32::try_from(self.raw.width).expect("validated by prepare_raw");
        let height = u32::try_from(self.raw.height).expect("validated by prepare_raw");
        orientation_size(width, height, self.orientation).1
    }

    fn pixel(&self, x: u32, y: u32) -> Option<[f32; 3]> {
        let width = u32::try_from(self.raw.width).expect("validated by prepare_raw");
        let height = u32::try_from(self.raw.height).expect("validated by prepare_raw");
        let (out_width, out_height) = orientation_size(width, height, self.orientation);
        if x >= out_width || y >= out_height {
            return None;
        }
        let (source_x, source_y) =
            orientation_source(x, y, width - 1, height - 1, self.orientation);
        let base = (source_y as usize * width as usize + source_x as usize) * 3;
        let channels = self.raw.rgb.get(base..base + 3)?;
        let clipped = channels.iter().any(|channel| *channel >= RAW_CLIP_LEVEL);
        Some([if clipped { 1.0 } else { 0.0 }; 3])
    }
}

/// Downsampled RAW pixels whose sampling footprint lies outside the JPEG's
/// field of view. An aspect-ratio crop leaves part of the RAW without a JPEG
/// counterpart; those pixels cannot carry a sample.
fn jpeg_overlap(
    alignment: &Alignment,
    jpeg_width: u32,
    jpeg_height: u32,
    target: &Image3,
    raw_width: u32,
    raw_height: u32,
    frame: AlignmentFrame,
) -> Vec<bool> {
    let max_x = f64::from(jpeg_width) - 1.0;
    let max_y = f64::from(jpeg_height) - 1.0;
    let footprint_x = (f64::from(jpeg_width - 1)
        / (f64::from(target.width) * alignment.scale.abs().max(1e-12)))
    .max(1.0);
    let footprint_y = (f64::from(jpeg_height - 1)
        / (f64::from(target.height) * alignment.scale_y.abs().max(1e-12)))
    .max(1.0);
    let margin_x = 2.0 * footprint_x;
    let margin_y = 2.0 * footprint_y;
    let (sin, cos) = (
        libm::sin(alignment.rotation_rad),
        libm::cos(alignment.rotation_rad),
    );
    let mut outside = vec![false; target.data.len()];
    for y in 0..target.height {
        for x in 0..target.width {
            let (centre_x, centre_y, footprint_x, footprint_y, frame_width, frame_height) =
                match frame {
                    AlignmentFrame::Raw => {
                        let scale_x = f64::from(raw_width) / f64::from(target.width);
                        let scale_y = f64::from(raw_height) / f64::from(target.height);
                        (
                            (f64::from(x) + 0.5) * scale_x - 0.5,
                            (f64::from(y) + 0.5) * scale_y - 0.5,
                            scale_x,
                            scale_y,
                            raw_width,
                            raw_height,
                        )
                    }
                    AlignmentFrame::Downsampled => (
                        f64::from(x),
                        f64::from(y),
                        1.0,
                        1.0,
                        target.width,
                        target.height,
                    ),
                };
            let (centre_jpeg_x, centre_jpeg_y) = alignment.raw_to_jpeg_with(
                centre_x,
                centre_y,
                frame_width,
                frame_height,
                jpeg_width,
                jpeg_height,
                sin,
                cos,
            );
            let mut inside = centre_jpeg_x >= margin_x
                && centre_jpeg_y >= margin_y
                && centre_jpeg_x <= max_x - margin_x
                && centre_jpeg_y <= max_y - margin_y;
            for (fx, fy) in jpeg_taps() {
                if !inside {
                    break;
                }
                let raw_x = centre_x + fx * footprint_x;
                let raw_y = centre_y + fy * footprint_y;
                let (jpeg_x, jpeg_y) = alignment.raw_to_jpeg_with(
                    raw_x,
                    raw_y,
                    frame_width,
                    frame_height,
                    jpeg_width,
                    jpeg_height,
                    sin,
                    cos,
                );
                if !(jpeg_x >= 0.0 && jpeg_y >= 0.0 && jpeg_x <= max_x && jpeg_y <= max_y) {
                    inside = false;
                    break;
                }
            }
            outside[y as usize * target.width as usize + x as usize] = !inside;
        }
    }
    outside
}

/// Per-pixel membership of `region`, mapped through the alignment onto the
/// downsampled RAW grid.
fn chart_exclusion(
    region: &ChartRegion,
    alignment: &Alignment,
    jpeg_width: u32,
    jpeg_height: u32,
    target: &Image3,
    raw_width: u32,
    raw_height: u32,
) -> Result<Vec<bool>, PrepError> {
    if region.jpeg_size() != (jpeg_width, jpeg_height) {
        return Err(PrepError::ChartRegionSize);
    }
    let scale_x = f64::from(raw_width) / f64::from(target.width);
    let scale_y = f64::from(raw_height) / f64::from(target.height);
    let mut inside = vec![false; target.data.len()];

    let mut min_x = f64::from(target.width);
    let mut min_y = f64::from(target.height);
    let mut max_x = 0.0f64;
    let mut max_y = 0.0f64;
    for corner in region.corners() {
        let (raw_x, raw_y) = alignment.jpeg_to_raw(
            corner.x,
            corner.y,
            jpeg_width,
            jpeg_height,
            raw_width,
            raw_height,
        );
        let x = (raw_x + 0.5) / scale_x - 0.5;
        let y = (raw_y + 0.5) / scale_y - 0.5;
        if !x.is_finite() || !y.is_finite() {
            return Err(PrepError::ChartRegionSize);
        }
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    let x0 = min_x.floor().clamp(0.0, f64::from(target.width - 1)) as u32;
    let y0 = min_y.floor().clamp(0.0, f64::from(target.height - 1)) as u32;
    let x1 = max_x.ceil().clamp(0.0, f64::from(target.width - 1)) as u32;
    let y1 = max_y.ceil().clamp(0.0, f64::from(target.height - 1)) as u32;
    for y in y0..=y1 {
        let raw_y = (f64::from(y) + 0.5) * scale_y - 0.5;
        for x in x0..=x1 {
            let raw_x = (f64::from(x) + 0.5) * scale_x - 0.5;
            let (jpeg_x, jpeg_y) =
                alignment.raw_to_jpeg(raw_x, raw_y, raw_width, raw_height, jpeg_width, jpeg_height);
            let index = y as usize * target.width as usize + x as usize;
            inside[index] = region.contains(Point::new(jpeg_x, jpeg_y));
        }
    }
    Ok(inside)
}

fn wb_channel(value: f32, multiplier: f64) -> f32 {
    (f64::from(value) * multiplier) as f32
}

/// The alignment's radial gain at `(x, y)`, on normalized radius from the
/// centre of a `width` by `height` frame.
fn pixel_gain(alignment: &Alignment, width: u32, height: u32, x: u32, y: u32) -> f32 {
    let center_x = (f64::from(width) - 1.0) * 0.5;
    let center_y = (f64::from(height) - 1.0) * 0.5;
    let x = (f64::from(x) - center_x) / center_x;
    let y = (f64::from(y) - center_y) / center_y;
    alignment.gain_at((x * x + y * y).sqrt()) as f32
}

/// Applies the alignment's radial gain on normalized radius from the centre.
fn apply_gain(mut image: Image3, alignment: &Alignment) -> Image3 {
    let width = image.width;
    let height = image.height;
    let row = width as usize;
    for (index, rgb) in image.data.iter_mut().enumerate() {
        let gain = pixel_gain(
            alignment,
            width,
            height,
            (index % row) as u32,
            (index / row) as u32,
        );
        rgb[0] *= gain;
        rgb[1] *= gain;
        rgb[2] *= gain;
    }
    image
}

/// Area-averages the JPEG over the footprint of one sample.
fn jpeg_footprint<J: JpegPixels + ?Sized>(
    jpeg: &J,
    alignment: &Alignment,
    center: (f64, f64),
    footprint: (f64, f64),
    frame_width: u32,
    frame_height: u32,
) -> Result<([f32; 3], bool), PrepError> {
    let mut sum = [0.0f64; 3];
    let mut count = 0.0f64;
    let mut near_clip = false;
    for (fx, fy) in jpeg_taps() {
        let x = center.0 + fx * footprint.0;
        let y = center.1 + fy * footprint.1;
        let (jx, jy) =
            alignment.raw_to_jpeg(x, y, frame_width, frame_height, jpeg.width(), jpeg.height());
        let Some(rgb) = jpeg.sample_bilinear(jx, jy) else {
            return Err(PrepError::SampleOutsideJpeg);
        };
        if !rgb.iter().all(|channel| channel.is_finite()) {
            return Err(PrepError::NonFiniteSample);
        }
        for (total, value) in sum.iter_mut().zip(rgb) {
            *total += f64::from(value);
        }
        count += 1.0;
        let (px, py) = nearest_pixel(jx, jy, jpeg.width(), jpeg.height());
        near_clip |= jpeg.near_clip(px, py);
    }
    Ok((
        [
            (sum[0] / count) as f32,
            (sum[1] / count) as f32,
            (sum[2] / count) as f32,
        ],
        near_clip,
    ))
}

fn clamp_rgb(rgb: [f32; 3]) -> [f32; 3] {
    rgb.map(|channel| channel.clamp(looklab_samples::MIN_RGB, looklab_samples::MAX_RGB))
}

fn wb_multipliers(wb: [f64; 3]) -> [f32; 3] {
    wb.map(|value| {
        (value as f32).clamp(
            looklab_samples::MIN_WB_MULTIPLIER,
            looklab_samples::MAX_WB_MULTIPLIER,
        )
    })
}

fn white_balance(wb: [f64; 3]) -> WhiteBalanceMultipliers {
    WhiteBalanceMultipliers {
        r: wb[0],
        g: wb[1],
        b: wb[2],
    }
}

fn nearest_pixel(x: f64, y: f64, width: u32, height: u32) -> (u32, u32) {
    let px = x.round().clamp(0.0, width as f64 - 1.0) as u32;
    let py = y.round().clamp(0.0, height as f64 - 1.0) as u32;
    (px, py)
}

/// EV at ISO 100 from the exposure equation, ISO 2720:1974.
fn exposure_hint_ev(metadata: &ParsedMetadata) -> f32 {
    let exif = &metadata.exif;
    let (Some(iso), Some(shutter), Some(aperture)) = (exif.iso, exif.exposure_time, exif.f_number)
    else {
        return 0.0;
    };
    let n = aperture.f_number();
    let t = shutter.seconds();
    let s = f64::from(iso.value());
    let ev = 2.0 * libm::log2(n) - libm::log2(t) - libm::log2(s / 100.0);
    if !ev.is_finite() {
        return 0.0;
    }
    ev.clamp(
        -f64::from(looklab_samples::MAX_EXPOSURE_HINT_EV),
        f64::from(looklab_samples::MAX_EXPOSURE_HINT_EV),
    ) as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::align::Alignment;

    #[test]
    fn an_aspect_crop_excludes_raw_pixels_outside_the_jpeg() {
        let target = Image3::new(100, 100, vec![[0.1; 3]; 10_000]).expect("target");
        let alignment = Alignment {
            scale: 1.0,
            scale_y: 505.0 / 599.0,
            rotation_rad: 0.0,
            tx: 0.0,
            ty: 0.0,
            k1: 0.0,
            k2: 0.0,
            gain: [0.0; 3],
            central_correlation: 1.0,
            residual_px: 0.0,
        };
        let outside = jpeg_overlap(&alignment, 900, 506, &target, 900, 600, AlignmentFrame::Raw);
        assert_eq!(outside.len(), 10_000);
        assert!(outside[0], "the top row is outside a centred 16:9 crop");
        assert!(
            outside[99 * 100 + 50],
            "the bottom row is outside a centred 16:9 crop"
        );
        assert!(
            !outside[50 * 100 + 50],
            "the centre is inside a centred 16:9 crop"
        );
        let count = outside.iter().filter(|value| **value).count();
        assert!(count > 0 && count < 10_000);

        let mut mask = build_mask(&target, &MaskOptions::default());
        mask.exclude_outside(&outside);
        assert!(mask.counts().outside > 0);
    }
}
