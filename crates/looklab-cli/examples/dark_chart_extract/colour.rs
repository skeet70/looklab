// SPDX-License-Identifier: AGPL-3.0-or-later
//! Section F: colour scoring of in-camera re-renders of the 0 EV RAF, one per film simulation.
//! Three predictors go through the production output path (`OutputPin::render`, sRGB):
//! F, the realized Look; T, the same Look with G, R, Λ and the residual at zero (tone and tint
//! only); and P, the realized Look's grey-axis response applied separately to each linear
//! Rec.2020 channel of the colorimetric input, with no colour parameters. P in linear sRGB is
//! recorded as a working-space sensitivity. ΔE is CAM16-UCS between encoded sRGB codes. Each
//! patch also carries its RAW input chroma, which classes it. The shadow verdict does not read
//! this section.

use looklab_color::ucs::delta_e_ucs;
use looklab_color::{Rgb, RgbSpace, Xyz};
use looklab_model::composition::{appearance_of_encoded, ucs_to_xyz};
use looklab_model::look::ColorLayer;
use looklab_model::output::REFERENCE_OUTPUT_PIN;
use looklab_model::solve::ucs_of_xyz;
use looklab_model::{Look, OutputPin, soft_clip};
use serde_json::{Value, json};

use crate::pins::{FrameContext, Pins};

/// Working space of P: the card's NEUTRAL space.
pub const P_SPACE: RgbSpace = RgbSpace::Rec2020;
/// Working space of the sensitivity variant of P.
pub const P_SENSITIVITY_SPACE: RgbSpace = RgbSpace::Srgb;
/// Scene luminance at which a patch's input chroma is read.
const INPUT_CHROMA_Y: f64 = 0.18;
/// `REFERENCE_OUTPUT_PIN` encodes sRGB.
const OUTPUT: RgbSpace = RgbSpace::Srgb;
/// Scene-linear grey sampled for P's curves: 0, then log-spaced points.
const CURVE_POINTS: i32 = 400;
const CURVE_MIN: f64 = 1e-5;
const CURVE_MAX: f64 = 4.0;

/// Whether exiftool's `FujiFilm:FilmMode` names the realization's family.
pub fn film_mode_matches(family: &str, film_mode: &str) -> bool {
    match family {
        "provia" => film_mode.contains("Provia"),
        "velvia" => film_mode.contains("Velvia"),
        "astia" => film_mode.contains("Astia"),
        "classic-chrome" => film_mode == "Classic Chrome",
        "classic-negative" => film_mode == "Classic Negative",
        "eterna" => film_mode == "Eterna",
        "eterna-bleach-bypass" => film_mode == "Bleach Bypass",
        "pro-neg-hi" => film_mode == "Pro Neg. Hi",
        "pro-neg-std" => film_mode == "Pro Neg. Std",
        _ => false,
    }
}

fn encode(linear: [f64; 3]) -> [f64; 3] {
    linear.map(|v| 255.0 * OUTPUT.encode(v.clamp(0.0, 1.0)))
}

fn preclip_xyz(look: &Look, xyz: Xyz) -> Xyz {
    ucs_to_xyz(look.eval(xyz))
}

/// Code, pre-clip linear sRGB and ΔE against the observation for one predictor.
fn scored(codes: [f64; 3], preclip: [f64; 3], observed: [f64; 3]) -> Value {
    let ucs = |c: [f64; 3]| appearance_of_encoded(Rgb::from_array(c.map(|v| v / 255.0)));
    json!({"codes": codes, "preclip": preclip, "de": delta_e_ucs(ucs(codes), ucs(observed))})
}

/// CAM16-UCS M′ of a patch's calibrated scene XYZ scaled to `INPUT_CHROMA_Y`.
pub fn input_chroma(xyz: Xyz) -> f64 {
    let xyz = xyz.to_array();
    let scale = INPUT_CHROMA_Y / xyz[1];
    let ucs = ucs_of_xyz(Xyz::from_array(xyz.map(|v| v * scale)));
    libm::hypot(ucs.a, ucs.b)
}

/// The realized Look's grey-axis response per linear channel of a D65 working space, pre-clip.
struct NeutralCurve {
    space: RgbSpace,
    y: Vec<f64>,
    f: Vec<[f64; 3]>,
}

impl NeutralCurve {
    fn of(look: &Look, space: RgbSpace) -> Self {
        let mut y = vec![0.0];
        y.extend((0..CURVE_POINTS).map(|i| {
            CURVE_MIN
                * libm::pow(
                    CURVE_MAX / CURVE_MIN,
                    f64::from(i) / f64::from(CURVE_POINTS - 1),
                )
        }));
        let f = y
            .iter()
            .map(|&v| {
                let grey = space.rgb_linear_to_xyz(Rgb::from_array([v; 3]));
                let out = space.xyz_to_rgb_linear(preclip_xyz(look, grey)).to_array();
                if out.iter().all(|c| c.is_finite()) {
                    out
                } else {
                    [0.0; 3]
                }
            })
            .collect();
        Self { space, y, f }
    }

    /// Piecewise linear in `y`; beyond the grid the last segment's slope continues, and a
    /// negative input mirrors through `f(0)`.
    fn apply(&self, x: f64, c: usize) -> f64 {
        if x < 0.0 {
            return 2.0 * self.f[0][c] - self.apply(-x, c);
        }
        let n = self.y.len();
        let i = self.y.partition_point(|&v| v <= x).clamp(1, n - 1);
        let (y0, y1) = (self.y[i - 1], self.y[i]);
        let (f0, f1) = (self.f[i - 1][c], self.f[i][c]);
        f0 + (f1 - f0) * (x - y0) / (y1 - y0)
    }

    /// Codes, pre-clip linear sRGB, and whether a working-space input channel was negative.
    fn predict(&self, xyz: Xyz, k: f64) -> ([f64; 3], [f64; 3], bool) {
        let input = self.space.xyz_to_rgb_linear(xyz).to_array();
        let toned = [0, 1, 2].map(|c| self.apply(input[c], c));
        let pre = OUTPUT
            .xyz_to_rgb_linear(self.space.rgb_linear_to_xyz(Rgb::from_array(toned)))
            .to_array();
        (
            encode(pre.map(|v| soft_clip(v, k))),
            pre,
            input.iter().any(|&v| v < 0.0),
        )
    }
}

pub struct Predictors {
    fitted: Look,
    tone_tint: Look,
    curves: [NeutralCurve; 2],
}

impl Predictors {
    pub fn new(look: &Look) -> Self {
        let mut tone_tint = look.clone();
        tone_tint.color = ColorLayer::zeros();
        tone_tint.residual.values.iter_mut().for_each(|v| *v = 0.0);
        Self {
            fitted: look.clone(),
            tone_tint,
            curves: [P_SPACE, P_SENSITIVITY_SPACE].map(|space| NeutralCurve::of(look, space)),
        }
    }

    /// F, T, P and the sensitivity P for one patch's scene XYZ against the observed sRGB medians.
    pub fn score(&self, xyz: Xyz, observed: [f64; 3]) -> Value {
        let (f_codes, f_pre) = render(&self.fitted, xyz);
        let (t_codes, t_pre) = render(&self.tone_tint, xyz);
        let k = self.fitted.clip.k;
        let (p_codes, p_pre, p_negative) = self.curves[0].predict(xyz, k);
        let (s_codes, s_pre, s_negative) = self.curves[1].predict(xyz, k);
        json!({
            "F": scored(f_codes, f_pre, observed),
            "T": scored(t_codes, t_pre, observed),
            "P": scored(p_codes, p_pre, observed),
            "P_sensitivity": scored(s_codes, s_pre, observed),
            "p_input_negative": [p_negative, s_negative],
            "input_chroma": input_chroma(xyz),
        })
    }
}

/// Codes and pre-clip linear sRGB of `look` at `xyz` through the production output pin.
fn render(look: &Look, xyz: Xyz) -> ([f64; 3], [f64; 3]) {
    let pin = OutputPin {
        clip_k: look.clip.k,
        ..REFERENCE_OUTPUT_PIN
    };
    let codes = encode(
        OUTPUT
            .xyz_to_rgb_linear(ucs_to_xyz(pin.render(look.eval(xyz))))
            .to_array(),
    );
    let preclip = OUTPUT.xyz_to_rgb_linear(preclip_xyz(look, xyz)).to_array();
    (codes, preclip)
}

/// Natural-log gains on the white-balanced camera R and B that zero the grey patches'
/// predicted-minus-observed a′b′ under the realized Look (Gauss-Newton, central differences).
/// `context` should carry no WB class, so that no fitted offset is applied; `greys` pairs each
/// grey patch's white-balanced camera RGB with its observed sRGB medians.
pub fn fit_wb_gains(
    pins: &Pins,
    context: &FrameContext<'_>,
    greys: &[([f64; 3], [f64; 3])],
) -> Result<Value, String> {
    const STEP: f64 = 1e-4;
    if greys.len() < 2 {
        return Err(format!(
            "{} usable grey patches; at least 2 needed",
            greys.len()
        ));
    }
    let residuals = |gains: [f64; 2]| -> Result<Vec<f64>, String> {
        let mut out = Vec::with_capacity(2 * greys.len());
        for (camera, observed) in greys {
            let scaled = [
                camera[0] * libm::exp(gains[0]),
                camera[1],
                camera[2] * libm::exp(gains[1]),
            ];
            let composed = pins.compose(scaled, context)?;
            let (codes, _) = render(&composed.look, composed.xyz);
            let ucs = |c: [f64; 3]| appearance_of_encoded(Rgb::from_array(c.map(|v| v / 255.0)));
            let (predicted, seen) = (ucs(codes), ucs(*observed));
            out.push(predicted.a - seen.a);
            out.push(predicted.b - seen.b);
        }
        Ok(out)
    };
    let rms = |r: &[f64]| (r.iter().map(|v| v * v).sum::<f64>() / r.len() as f64).sqrt();
    let dot = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f64>();
    let start = residuals([0.0; 2])?;
    let mut gains = [0.0; 2];
    let mut converged = false;
    for _ in 0..50 {
        let r = residuals(gains)?;
        let mut columns = [Vec::new(), Vec::new()];
        for (k, column) in columns.iter_mut().enumerate() {
            let (mut up, mut down) = (gains, gains);
            up[k] += STEP;
            down[k] -= STEP;
            let (ru, rd) = (residuals(up)?, residuals(down)?);
            *column = ru
                .iter()
                .zip(&rd)
                .map(|(u, d)| (u - d) / (2.0 * STEP))
                .collect();
        }
        let (a00, a01, a11) = (
            dot(&columns[0], &columns[0]),
            dot(&columns[0], &columns[1]),
            dot(&columns[1], &columns[1]),
        );
        let (b0, b1) = (dot(&columns[0], &r), dot(&columns[1], &r));
        let det = a00 * a11 - a01 * a01;
        if det.abs() <= f64::EPSILON * a00 * a11 {
            return Err("the grey patches do not determine both gains".to_owned());
        }
        let step = [-(a11 * b0 - a01 * b1) / det, -(a00 * b1 - a01 * b0) / det];
        gains = [gains[0] + step[0], gains[1] + step[1]];
        if step[0].abs().max(step[1].abs()) < 1e-7 {
            converged = true;
            break;
        }
    }
    let end = residuals(gains)?;
    Ok(json!({
        "gains": gains,
        "rms_before": rms(&start),
        "rms_after": rms(&end),
        "patches": greys.len(),
        "converged": converged,
    }))
}

pub fn definitions() -> Value {
    json!({
        "F": "realized Look (published revision, firmware offset, body offsets), production output pin",
        "T": "F with G, R, Λ and the residual at zero: fitted tone and tint only",
        "P": format!("F's grey-axis response as three 1-D curves from scene-linear grey to pre-clip linear {} channels, applied to each {} channel of the colorimetric input, converted to linear sRGB, then the V1 soft clip at F's k and the sRGB encode; no colour parameters; a negative input channel mirrors through the curve's value at 0", P_SPACE.name(), P_SPACE.name()),
        "P_sensitivity": format!("P with its curves in linear {}", P_SENSITIVITY_SPACE.name()),
        "delta_e": "CAM16-UCS between encoded sRGB codes (appearance_of_encoded)",
        "input_chroma": format!("CAM16-UCS M′ of the patch's calibrated 0 EV RAW XYZ (pinned body transform, WB) scaled to Y = {INPUT_CHROMA_Y}"),
        "p_space": P_SPACE.name(),
    })
}
