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

/// A Look's colour request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WantedColours {
    /// At most two missing sectors, in hue order.
    pub named: Vec<HueSector>,
    /// More sectors are missing than are named.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub others_missing: bool,
}

impl WantedColours {
    pub fn is_empty(&self) -> bool {
        self.named.is_empty()
    }
}

/// The request for a Look's published document. Empty when the document publishes no density
/// for the canonical probes or no sector is missing.
pub fn wanted_colours(document: &LookDocument) -> WantedColours {
    let Some(density) = document.uncertainty.density.as_ref() else {
        return WantedColours::default();
    };
    let probes = looklab_model::probes::v1();
    if density.values.len() != probes.probes.len() {
        return WantedColours::default();
    }
    let mut counts = [SectorCount::default(); HUE_SECTOR_BOUNDS.len()];
    for (probe, value) in probes.probes.iter().zip(&density.values) {
        let input = LookInput::new(probe.xyz);
        if input.c_in < VIVID_INPUT_CHROMA || !WANTED_COLOUR_STOPS.contains(&input.s) {
            continue;
        }
        let count = &mut counts[HueSector::of(input.h_in) as usize];
        count.probes += 1;
        count.dense += usize::from(*value >= WANTED_COLOUR_DENSITY_FLOOR);
    }
    rank(&counts)
}

/// One sector's vivid mid-tone probes and how many of them are density-true.
#[derive(Clone, Copy, Debug, Default)]
struct SectorCount {
    probes: usize,
    dense: usize,
}

impl SectorCount {
    fn missing(self) -> bool {
        self.probes > 0 && (self.dense as f64) < MISSING_SECTOR_SHARE * self.probes as f64
    }
}

/// Names the missing sectors by lowest density-true share, then most probes (the larger gap),
/// then hue order; shares compare exactly as fractions.
fn rank(counts: &[SectorCount; HUE_SECTOR_BOUNDS.len()]) -> WantedColours {
    let mut missing: Vec<(SectorCount, HueSector)> = counts
        .iter()
        .zip(HUE_SECTOR_BOUNDS)
        .filter(|(count, _)| count.missing())
        .map(|(count, (_, sector))| (*count, sector))
        .collect();
    missing.sort_by(|(left, left_sector), (right, right_sector)| {
        (left.dense * right.probes)
            .cmp(&(right.dense * left.probes))
            .then(right.probes.cmp(&left.probes))
            .then(left_sector.cmp(right_sector))
    });
    let mut named: Vec<HueSector> = missing
        .iter()
        .take(NAMED_SECTORS)
        .map(|(_, sector)| *sector)
        .collect();
    named.sort();
    WantedColours {
        named,
        others_missing: missing.len() > NAMED_SECTORS,
    }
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

    fn counts(pairs: [(usize, usize); 8]) -> [SectorCount; 8] {
        pairs.map(|(probes, dense)| SectorCount { probes, dense })
    }

    #[test]
    fn missing_sectors_rank_by_share_then_size_then_hue_and_show_in_hue_order() {
        // Every sector empty: the two largest gaps, greens (41) then reds (30, before pinks).
        let empty = counts([
            (30, 0),
            (7, 0),
            (8, 0),
            (41, 0),
            (8, 0),
            (23, 0),
            (14, 0),
            (30, 0),
        ]);
        assert_eq!(
            rank(&empty),
            WantedColours {
                named: vec![HueSector::Reds, HueSector::Greens],
                others_missing: true,
            }
        );
        // Shares compare exactly: 1/2 is not missing, and 2/8 ties 1/4, so size then hue decide.
        let mut partial = counts([
            (30, 15),
            (8, 2),
            (4, 1),
            (41, 30),
            (8, 2),
            (23, 20),
            (14, 14),
            (30, 20),
        ]);
        assert_eq!(
            rank(&partial),
            WantedColours {
                named: vec![HueSector::Oranges, HueSector::Teals],
                others_missing: true,
            }
        );
        partial[4] = SectorCount {
            probes: 8,
            dense: 8,
        };
        assert_eq!(
            rank(&partial),
            WantedColours {
                named: vec![HueSector::Oranges, HueSector::Yellows],
                others_missing: false,
            }
        );
        let none = counts([
            (30, 30),
            (7, 7),
            (8, 8),
            (41, 41),
            (8, 8),
            (23, 23),
            (14, 14),
            (30, 30),
        ]);
        assert!(rank(&none).is_empty());
    }
}
