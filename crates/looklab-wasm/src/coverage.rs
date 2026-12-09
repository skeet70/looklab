// SPDX-License-Identifier: AGPL-3.0-or-later
//! A 2D chromaticity histogram of prepared samples, for the live coverage map.

use serde::Serialize;

use crate::error::FacadeError;

pub const COVERAGE_BINS: u32 = 32;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CoverageMap {
    pub bins: u32,
    pub counts: Vec<u32>,
    pub max: u32,
    pub samples: u64,
    /// All output samples, including black samples with no chromaticity.
    pub total_samples: u64,
    pub images: usize,
}

impl CoverageMap {
    pub fn empty() -> Self {
        let bins = COVERAGE_BINS as usize;
        Self {
            bins: COVERAGE_BINS,
            counts: vec![0; bins * bins],
            max: 0,
            samples: 0,
            total_samples: 0,
            images: 0,
        }
    }

    /// Adds a validated sample blob without retaining it.
    ///
    /// # Errors
    /// Rejects a sample blob the bounded reader rejects.
    pub fn add_blob(&mut self, blob: &[u8]) -> Result<(), FacadeError> {
        let set =
            looklab_samples::decode(blob).map_err(|error| FacadeError::Reply(error.to_string()))?;
        self.add_set(&set);
        Ok(())
    }

    fn add_set(&mut self, set: &looklab_samples::SampleSet) {
        let bins = self.bins as usize;
        self.total_samples += set.n() as u64;
        self.images += 1;
        for rgb in set.out_rgb() {
            let sum = rgb[0] + rgb[1] + rgb[2];
            if !(sum.is_finite() && sum > 0.0) {
                continue;
            }
            let x = (rgb[0] / sum).clamp(0.0, 1.0);
            let y = (rgb[1] / sum).clamp(0.0, 1.0);
            let bx = ((x * bins as f32) as usize).min(bins - 1);
            let by = ((y * bins as f32) as usize).min(bins - 1);
            let count = &mut self.counts[by * bins + bx];
            *count += 1;
            self.max = self.max.max(*count);
            self.samples += 1;
        }
    }
}

/// Counts prepared samples into `r/(r+g+b)`, `g/(r+g+b)` bins.
///
/// # Errors
/// Rejects a sample blob the bounded reader rejects.
pub fn coverage_map(blobs: &[Vec<u8>]) -> Result<CoverageMap, FacadeError> {
    let mut map = CoverageMap::empty();
    for blob in blobs {
        map.add_blob(blob)?;
    }
    Ok(map)
}

/// Exact coverage and a bounded, evenly strided display of output RGB values.
/// Decode one blob at a time and increase the stride as the selection grows.
///
/// # Errors
/// Rejects a sample blob the bounded reader rejects.
pub fn inspect_samples<'a>(
    blobs: impl IntoIterator<Item = &'a [u8]>,
    limit: usize,
) -> Result<(CoverageMap, Vec<[f32; 3]>), FacadeError> {
    let mut map = CoverageMap::empty();
    let mut points = Vec::new();
    let mut stride = 1_u64;
    let mut index = 0_u64;
    for blob in blobs {
        let set =
            looklab_samples::decode(blob).map_err(|error| FacadeError::Reply(error.to_string()))?;
        map.add_set(&set);
        if limit == 0 {
            continue;
        }
        for rgb in set.out_rgb() {
            if index.is_multiple_of(stride) {
                if points.len() == limit {
                    stride *= 2;
                    let mut keep = true;
                    points.retain(|_| {
                        let retained = keep;
                        keep = !keep;
                        retained
                    });
                }
                if index.is_multiple_of(stride) {
                    points.push(*rgb);
                }
            }
            index += 1;
        }
    }
    Ok((map, points))
}

/// Downsampled output RGB values for the payload inspector canvases.
///
/// # Errors
/// Rejects a sample blob the bounded reader rejects.
pub fn sample_points(blobs: &[Vec<u8>], limit: usize) -> Result<Vec<[f32; 3]>, FacadeError> {
    let sets = blobs
        .iter()
        .map(|blob| {
            looklab_samples::decode(blob).map_err(|error| FacadeError::Reply(error.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let total: usize = sets.iter().map(looklab_samples::SampleSet::n).sum();
    let stride = total.div_ceil(limit.max(1)).max(1);
    let mut out = Vec::with_capacity(total.min(limit.max(1)));
    let mut index = 0;
    for set in &sets {
        for rgb in set.out_rgb() {
            if index % stride == 0 && out.len() < limit {
                out.push(*rgb);
            }
            index += 1;
        }
    }
    Ok(out)
}
