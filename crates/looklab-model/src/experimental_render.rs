// SPDX-License-Identifier: AGPL-3.0-or-later
//! Renderer-only lower-shoulder study (docs/02 §3.4). Neither law selection nor
//! results are production artifact pins or fitting inputs.

use looklab_color::{RgbSpace, Xyz};

use crate::Look;
use crate::clip::{SoftClipDerivatives, soft_clip, soft_clip_derivatives};
use crate::composition::{RenderableAppearance, checked_appearance, ucs_to_xyz};
use crate::domain_penalty::DomainViolation;

/// Explicit study law, intentionally not serializable as a production clip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExperimentalLaw {
    TanhSoftV1,
    LowerC2V2,
}

impl ExperimentalLaw {
    /// `k` is the shoulder width, in the production interval [0.005, 0.1].
    pub fn channel(self, x: f64, k: f64) -> f64 {
        assert!((0.005..=0.1).contains(&k));
        if self == Self::TanhSoftV1 || x >= k {
            soft_clip(x, k)
        } else if x <= 0.0 {
            0.0
        } else {
            let t = x / k;
            k * t * t * t * (6.0 + t * (-8.0 + 3.0 * t))
        }
    }

    /// For c=k f(x/k), c_x=f', c_k=f-t f', c_xx=f''/k,
    /// c_xk=-t f''/k and c_kk=t² f''/k. The joins are C² in both coordinates.
    pub fn derivatives(self, x: f64, k: f64) -> SoftClipDerivatives {
        let value = self.channel(x, k);
        if self == Self::TanhSoftV1 || x >= k {
            return soft_clip_derivatives(x, k);
        }
        if x <= 0.0 {
            return SoftClipDerivatives {
                value,
                first: 0.0,
                second: 0.0,
                first_k: 0.0,
                second_k: 0.0,
                mixed: 0.0,
            };
        }
        let t = x / k;
        let second = 12.0 * t * (1.0 - t) * (3.0 - 5.0 * t) / k;
        SoftClipDerivatives {
            value,
            first: t * t * (18.0 + t * (-32.0 + 15.0 * t)),
            second,
            first_k: -12.0 * t * t * t * (1.0 - t) * (1.0 - t),
            second_k: t * t * second,
            mixed: -t * second,
        }
    }

    /// Direct output RGB: no gamut projection or appearance round-trip.
    pub fn render_linear(self, preclip: [f64; 3], space: RgbSpace, k: f64) -> StudyPixel {
        let linear = preclip.map(|x| self.channel(x, k));
        let encoded = linear.map(|x| space.encode(x));
        let code8 = encoded.map(|x| (255.0 * x).round() as u8);
        StudyPixel {
            law: self,
            preclip,
            linear,
            encoded,
            code8,
        }
    }

    /// Evaluate the existing published appearance blend and its checked inverse.
    /// Neutral black has explicit zero preclip RGB, not a fabricated CAM16 inverse.
    pub fn render_look(
        self,
        look: &Look,
        xyz: Xyz,
        space: RgbSpace,
        k: f64,
    ) -> Result<StudyPixel, DomainViolation> {
        let preclip = match checked_appearance(look, xyz)? {
            RenderableAppearance::Interior(inverse) => space
                .xyz_to_rgb_linear(ucs_to_xyz(inverse.appearance))
                .to_array(),
            RenderableAppearance::NeutralBlack => [0.0; 3],
        };
        Ok(self.render_linear(preclip, space, k))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StudyPixel {
    pub law: ExperimentalLaw,
    pub preclip: [f64; 3],
    pub linear: [f64; 3],
    pub encoded: [f64; 3],
    /// Full-range 8-bit nearest-integer encoded boundary.
    pub code8: [u8; 3],
}

#[cfg(test)]
mod tests {
    use super::*;
    use ExperimentalLaw::{LowerC2V2 as V2, TanhSoftV1 as V1};

    #[test]
    fn v1_replays_and_v2_orders_and_joins() {
        for k in [0.005, 0.03, 0.1] {
            let mut previous = 0.0;
            for i in -1000..=2000 {
                let x = f64::from(i) / 1000.0;
                assert_eq!(V1.channel(x, k).to_bits(), soft_clip(x, k).to_bits());
                let next = V2.channel(x, k);
                assert!(next >= previous && next <= 1.0);
                if x >= k {
                    assert_eq!(next.to_bits(), soft_clip(x, k).to_bits());
                }
                previous = next;
            }
            assert_eq!(V2.derivatives(0.0, k).first, 0.0);
            assert_eq!(V2.derivatives(k, k).first, 1.0);
            assert_eq!(V2.derivatives(1.0 - k, k).first, 1.0);
            for join in [0.0, k, 1.0 - k] {
                let exact = V2.derivatives(join, k);
                for direction in [-1.0, 1.0] {
                    let nearby = V2.derivatives(join + direction * 1e-10, k);
                    assert!((nearby.value - exact.value).abs() < 2e-10);
                    assert!((nearby.first - exact.first).abs() < 1e-7);
                    assert!(nearby.second.abs() < 0.001);
                    assert!(nearby.first_k.abs() < 1e-7);
                    assert!(nearby.second_k.abs() < 0.001);
                    assert!(nearby.mixed.abs() < 0.001);
                }
            }
        }
    }

    #[test]
    fn derivatives_match_central_differences() {
        let k = 0.03;
        let h = 1e-7;
        for x in [-0.01, 0.003, 0.015, 0.025, 0.5, 0.99, 1.01] {
            let d = V2.derivatives(x, k);
            let xp = V2.derivatives(x + h, k);
            let xm = V2.derivatives(x - h, k);
            let kp = V2.derivatives(x, k + h);
            let km = V2.derivatives(x, k - h);
            for (analytic, numeric) in [
                (d.first, (xp.value - xm.value) / (2.0 * h)),
                (d.first_k, (kp.value - km.value) / (2.0 * h)),
                (d.second, (xp.first - xm.first) / (2.0 * h)),
                (d.mixed, (kp.first - km.first) / (2.0 * h)),
                (d.second_k, (kp.first_k - km.first_k) / (2.0 * h)),
            ] {
                assert!(
                    (analytic - numeric).abs() < 1e-5,
                    "{x}: {analytic} vs {numeric}"
                );
            }
        }
    }

    #[test]
    fn actual_look_and_partial_channel_blacks() {
        let space = RgbSpace::Srgb;
        let look = Look::colorimetric();
        let k = 0.005;
        let xyz = space.rgb_linear_to_xyz(looklab_color::Rgb::new(0.0001, 0.0001, 0.0001));
        let old = V1.render_look(&look, xyz, space, k).unwrap();
        let new = V2.render_look(&look, xyz, space, k).unwrap();
        assert_eq!(old.preclip, new.preclip);
        assert!(new.preclip.iter().all(|x| *x > 0.0));
        assert!(old.code8.iter().all(|x| *x > 0));
        assert_eq!(new.code8, [0; 3]);
        let partial = V2.render_linear([-0.01, 0.2, 0.0001], space, k);
        assert_eq!(partial.linear[0], 0.0);
        assert_eq!(partial.linear[1], 0.2);
        assert!(partial.linear[2] > 0.0);
        assert_eq!(partial.code8, [0, 124, 0]);
        let xyz = space.rgb_linear_to_xyz(looklab_color::Rgb::new(-0.01, 0.2, 0.0001));
        let rendered = V2.render_look(&look, xyz, space, k).unwrap();
        assert!(rendered.preclip[0] < 0.0);
        assert_eq!(rendered.linear[0], 0.0);
        assert_eq!(rendered.linear[1], rendered.preclip[1]);
        assert_eq!(rendered.code8, [0, 124, 0]);
        assert_eq!(
            V2.render_look(&look, Xyz::new(0.0, 0.0, 0.0), space, k)
                .unwrap()
                .code8,
            [0; 3]
        );
    }
}
