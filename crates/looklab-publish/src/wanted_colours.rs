// SPDX-License-Identifier: AGPL-3.0-or-later
//! The colours a Look's published density lacks, named for its wanted-shots request
//! (docs/05 §8.1, docs/08 §4.2). Derived from the published document alone, so anyone can
//! reproduce it, and it changes only when a new version publishes.

use looklab_model::{LookDocument, LookInput};
use serde::{Deserialize, Serialize};

/// A named sector of input hue: the CAM16-UCS hue angle of the scene colour at the reference
/// viewing conditions (`LookInput::h_in`). Declared in hue order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HueSector {
    Reds,
    Oranges,
    Yellows,
    Greens,
    Teals,
    Blues,
    Purples,
    Pinks,
}

/// Each sector's inclusive lower bound in degrees of input hue, ascending. A sector runs to the
/// next bound, and pinks run through 0° to the reds bound. The CAM16 unique hues (red 20.14°,
/// yellow 90°, green 164.25°, blue 237.53°; Li et al. 2017, CAM16, after CIECAM02's unique-hue
/// data) fall inside reds, yellows, greens and blues.
pub const HUE_SECTOR_BOUNDS: [(f64, HueSector); 8] = [
    (5.0, HueSector::Reds),
    (40.0, HueSector::Oranges),
    (70.0, HueSector::Yellows),
    (110.0, HueSector::Greens),
    (185.0, HueSector::Teals),
    (215.0, HueSector::Blues),
    (275.0, HueSector::Purples),
    (320.0, HueSector::Pinks),
];

impl HueSector {
    /// The sector of an input hue in degrees, `0 ≤ h_in < 360`.
    pub fn of(h_in: f64) -> Self {
        HUE_SECTOR_BOUNDS
            .iter()
            .rev()
            .find(|(lower, _)| h_in >= *lower)
            .map_or(Self::Pinks, |(_, sector)| *sector)
    }
}

/// Input chroma (`LookInput::c_in`, CAM16-UCS M′) from which a probe counts as vivid.
pub const VIVID_INPUT_CHROMA: f64 = 20.0;

/// Scene exposures (`LookInput::s`, stops from mid grey) the request reads. Unlike the report's
/// mid-tone phrase (−2 ≤ s < 0), it includes s = 0 through +1, where chart colours and most
/// photographed colours sit.
pub const WANTED_COLOUR_STOPS: core::ops::RangeInclusive<f64> = -2.0..=1.0;

/// A probe is density-true when its published density reaches the fit's density floor, the rule
/// of the fit's own density flag (`FitOptions::density_floor`).
pub const WANTED_COLOUR_DENSITY_FLOOR: f64 = 0.01;

/// A sector is missing when fewer than this share of its vivid mid-tone probes are density-true
/// (tentative).
pub const MISSING_SECTOR_SHARE: f64 = 0.5;

/// The most colours one request names.
const NAMED_SECTORS: usize = 2;

/// The missing sectors with the lowest density-true share, at most two, in hue order; ties in
/// share go to the earlier sector. Empty when the document publishes no density for the
/// canonical probes or no sector is missing.
pub fn wanted_colours(document: &LookDocument) -> Vec<HueSector> {
    let Some(density) = document.uncertainty.density.as_ref() else {
        return Vec::new();
    };
    let probes = looklab_model::probes::v1();
    if density.values.len() != probes.probes.len() {
        return Vec::new();
    }
    let mut counts = [(0_usize, 0_usize); HUE_SECTOR_BOUNDS.len()];
    for (probe, value) in probes.probes.iter().zip(&density.values) {
        let input = LookInput::new(probe.xyz);
        if input.c_in < VIVID_INPUT_CHROMA || !WANTED_COLOUR_STOPS.contains(&input.s) {
            continue;
        }
        let (total, dense) = &mut counts[HueSector::of(input.h_in) as usize];
        *total += 1;
        *dense += usize::from(*value >= WANTED_COLOUR_DENSITY_FLOOR);
    }
    let mut missing: Vec<(f64, HueSector)> = HUE_SECTOR_BOUNDS
        .iter()
        .zip(counts)
        .filter(|(_, (total, _))| *total > 0)
        .map(|((_, sector), (total, dense))| (dense as f64 / total as f64, *sector))
        .filter(|(share, _)| *share < MISSING_SECTOR_SHARE)
        .collect();
    missing.sort_by(|left, right| left.0.total_cmp(&right.0).then(left.1.cmp(&right.1)));
    let mut named: Vec<HueSector> = missing
        .into_iter()
        .take(NAMED_SECTORS)
        .map(|(_, sector)| sector)
        .collect();
    named.sort();
    named
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vivid_counts() -> [usize; 8] {
        let mut counts = [0; 8];
        for probe in looklab_model::probes::v1().probes {
            let input = LookInput::new(probe.xyz);
            if input.c_in >= VIVID_INPUT_CHROMA && WANTED_COLOUR_STOPS.contains(&input.s) {
                counts[HueSector::of(input.h_in) as usize] += 1;
            }
        }
        counts
    }

    #[test]
    fn hue_sectors_follow_their_bounds_and_wrap_through_zero() {
        assert_eq!(HueSector::of(0.0), HueSector::Pinks);
        assert_eq!(HueSector::of(4.9), HueSector::Pinks);
        assert_eq!(HueSector::of(5.0), HueSector::Reds);
        assert_eq!(HueSector::of(20.14), HueSector::Reds);
        assert_eq!(HueSector::of(90.0), HueSector::Yellows);
        assert_eq!(HueSector::of(164.25), HueSector::Greens);
        assert_eq!(HueSector::of(237.53), HueSector::Blues);
        assert_eq!(HueSector::of(359.9), HueSector::Pinks);
    }

    #[test]
    fn every_sector_has_vivid_mid_tone_probes() {
        let counts = vivid_counts();
        assert!(counts.iter().all(|count| *count >= 2), "{counts:?}");
    }
}
