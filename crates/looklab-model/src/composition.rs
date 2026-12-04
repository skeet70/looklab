// SPDX-License-Identifier: AGPL-3.0-or-later
//! Evaluation of a Look document's target: its layered Look, or for a LUT-defined
//! Look without layers, the composition `scene XYZ → declared encoding → LUT →
//! output → CAM16-UCS` (docs/02 §3.8).

use looklab_color::cam16::Chroma;
use looklab_color::ucs::{Ucs, UcsSpace, ucs_to_jmh};
use looklab_color::{Rgb, RgbSpace, Xyz};

use crate::baseline::{is_neutral_baseline, neutral_baseline_srgb_v1};
use crate::domain_penalty::{DomainViolation, PublishedInverse, check_published_inverse};
use crate::file::{
    BaseReference, DeclaredEncoding, Gamut, LogTransfer, LookDocument, LutData, OutputEncoding,
};
use crate::look::{Look, LookInput};
use crate::solve;

/// CAM16-UCS `J'a'b'` to XYZ under the reference viewing conditions.
pub fn ucs_to_xyz(ucs: Ucs) -> Xyz {
    let jmh = ucs_to_jmh(ucs, UcsSpace::Ucs);
    solve::reference_model().cam16_to_xyz(jmh.j, Chroma::M(jmh.m), jmh.h)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RenderableAppearance {
    Interior(PublishedInverse),
    NeutralBlack,
}

impl RenderableAppearance {
    pub fn appearance(&self) -> Ucs {
        match self {
            Self::Interior(inverse) => inverse.appearance,
            Self::NeutralBlack => Ucs::new(0.0, 0.0, 0.0),
        }
    }
}

impl TryFrom<Ucs> for RenderableAppearance {
    type Error = DomainViolation;

    fn try_from(appearance: Ucs) -> Result<Self, Self::Error> {
        if appearance.j == 0.0 && appearance.a == 0.0 && appearance.b == 0.0 {
            Ok(Self::NeutralBlack)
        } else {
            check_published_inverse(appearance).map(Self::Interior)
        }
    }
}

/// Published pre-clip appearance, including the neutral-black rendering boundary.
pub fn checked_appearance(look: &Look, xyz: Xyz) -> Result<RenderableAppearance, DomainViolation> {
    let input = LookInput::new(xyz);
    let values = look.layer_values(&input);
    let paths = look.chroma_paths(&input, &values);
    RenderableAppearance::try_from(paths.published())
}

/// Why a composition cannot be evaluated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompositionError {
    Unsupported(&'static str),
    /// The display base is not pinned.
    Unpinned,
    /// A pinned Look base is not embedded in the document.
    MissingBase,
}

impl core::fmt::Display for CompositionError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Unsupported(what) => write!(formatter, "unsupported {what}"),
            Self::Unpinned => formatter.write_str("the display base is not pinned"),
            Self::MissingBase => formatter.write_str("the pinned base Look is missing"),
        }
    }
}

impl std::error::Error for CompositionError {}

/// The function a Look document evaluates.
#[derive(Clone, Debug)]
pub enum Target<'a> {
    Layered(&'a Look),
    Composition(Composition<'a>),
}

impl<'a> Target<'a> {
    pub fn layers(&self) -> Option<&'a Look> {
        match self {
            Self::Layered(look) => Some(look),
            Self::Composition(_) => None,
        }
    }

    /// Rendered appearance in the sRGB output: the layered Look through its output
    /// clip, or the composition's LUT output.
    pub fn appearance(&self, xyz: Xyz) -> Result<Ucs, DomainViolation> {
        match self {
            Self::Layered(look) => {
                let appearance = checked_appearance(look, xyz)?.appearance();
                Ok(look.output_encode(appearance, RgbSpace::Srgb))
            }
            Self::Composition(composition) => composition.appearance(xyz),
        }
    }

    /// The layered Look's pre-clip appearance, or the composition's output appearance
    /// with an undefined input contracted toward the neutral of its luminance.
    pub fn eval(&self, xyz: Xyz) -> Ucs {
        match self {
            Self::Layered(look) => look.eval(xyz),
            Self::Composition(composition) => composition.contracted_appearance(xyz),
        }
    }

    /// sRGB-encoded output codes of [`Self::appearance`].
    pub fn encoded(&self, xyz: Xyz) -> Result<Rgb, DomainViolation> {
        match self {
            Self::Layered(_) => {
                let linear = RgbSpace::Srgb.xyz_to_rgb_linear(ucs_to_xyz(self.appearance(xyz)?));
                Ok(Rgb::new(
                    RgbSpace::Srgb.encode(linear.r),
                    RgbSpace::Srgb.encode(linear.g),
                    RgbSpace::Srgb.encode(linear.b),
                ))
            }
            Self::Composition(composition) => composition.encoded(xyz),
        }
    }
}

#[derive(Clone, Debug)]
enum Input<'a> {
    SceneLog,
    NeutralBaseline,
    Base(Box<Target<'a>>),
}

/// `scene XYZ → encoding → LUT → sRGB output`, evaluated without a fit.
#[derive(Clone, Debug)]
pub struct Composition<'a> {
    input: Input<'a>,
    lut: &'a LutData,
}

impl<'a> Composition<'a> {
    /// `base` is the pinned base Look a display-referred encoding renders through;
    /// the neutral baseline needs none.
    pub fn new(
        encoding: &DeclaredEncoding,
        output: OutputEncoding,
        lut: &'a LutData,
        base: Option<&'a LookDocument>,
    ) -> Result<Self, CompositionError> {
        if output != OutputEncoding::Srgb {
            return Err(CompositionError::Unsupported("output encoding"));
        }
        let input = match encoding {
            DeclaredEncoding::SceneReferred { transfer, gamut } => {
                if *transfer != LogTransfer::Flog2 || *gamut != Gamut::Fgamut {
                    return Err(CompositionError::Unsupported("scene-referred encoding"));
                }
                Input::SceneLog
            }
            DeclaredEncoding::DisplayReferred {
                base: reference,
                status,
            } => {
                if !status.is_pinned() {
                    return Err(CompositionError::Unpinned);
                }
                Self::display_input(reference, base)?
            }
        };
        Ok(Self { input, lut })
    }

    /// A display-referred LUT rendered on `baseline` instead of its declared base.
    pub fn on_baseline(
        output: OutputEncoding,
        lut: &'a LutData,
        baseline: &BaseReference,
        base: Option<&'a LookDocument>,
    ) -> Result<Self, CompositionError> {
        if output != OutputEncoding::Srgb {
            return Err(CompositionError::Unsupported("output encoding"));
        }
        Ok(Self {
            input: Self::display_input(baseline, base)?,
            lut,
        })
    }

    fn display_input(
        reference: &BaseReference,
        base: Option<&'a LookDocument>,
    ) -> Result<Input<'a>, CompositionError> {
        if is_neutral_baseline(reference) {
            return Ok(Input::NeutralBaseline);
        }
        match reference {
            BaseReference::Look { .. } => {
                let base = base.ok_or(CompositionError::MissingBase)?;
                Ok(Input::Base(Box::new(base.target()?)))
            }
            BaseReference::BodyRealization { .. } | BaseReference::FamilyRendering { .. } => {
                Err(CompositionError::Unpinned)
            }
        }
    }

    /// The pinned base this composition renders through, if it is a measured Look.
    pub fn base(&self) -> Option<&Target<'a>> {
        match &self.input {
            Input::Base(base) => Some(base),
            Input::SceneLog | Input::NeutralBaseline => None,
        }
    }

    /// The code the LUT reads at `xyz`, in the declared encoding's units.
    pub fn input_code(&self, xyz: Xyz) -> Result<Rgb, DomainViolation> {
        match &self.input {
            Input::SceneLog => {
                let linear =
                    looklab_color::spaces::fgamut_from_xyz_matrix().mul_vec([xyz.x, xyz.y, xyz.z]);
                Ok(Rgb::new(
                    looklab_color::flog2::encode(linear[0]),
                    looklab_color::flog2::encode(linear[1]),
                    looklab_color::flog2::encode(linear[2]),
                ))
            }
            Input::NeutralBaseline => Ok(neutral_baseline_srgb_v1(
                RgbSpace::Srgb.xyz_to_rgb_linear(xyz),
            )),
            Input::Base(base) => base.encoded(xyz),
        }
    }

    /// sRGB-encoded LUT output.
    pub fn lut_output(&self, code: Rgb) -> Rgb {
        let record = self.lut;
        let normalize = |value: f64, channel: usize| {
            (value - record.domain_min[channel])
                / (record.domain_max[channel] - record.domain_min[channel])
        };
        let at = [
            normalize(code.r, 0),
            normalize(code.g, 1),
            normalize(code.b, 2),
        ];
        Rgb::from_array(tetrahedral(self.lut, at))
    }

    pub fn encoded(&self, xyz: Xyz) -> Result<Rgb, DomainViolation> {
        Ok(self.lut_output(self.input_code(xyz)?))
    }

    pub fn appearance(&self, xyz: Xyz) -> Result<Ucs, DomainViolation> {
        Ok(appearance_of_encoded(self.encoded(xyz)?))
    }

    fn contracted_appearance(&self, xyz: Xyz) -> Ucs {
        if let Ok(appearance) = self.appearance(xyz) {
            return appearance;
        }
        let white = solve::reference_white();
        let neutral = white.scale(xyz.y.max(0.0) / white.y);
        let Ok(mut appearance) = self.appearance(neutral) else {
            return Ucs::new(f64::NAN, f64::NAN, f64::NAN);
        };
        let mut inside = 0.0;
        let mut outside = 1.0;
        for _ in 0..32 {
            let middle = 0.5 * (inside + outside);
            let candidate = Xyz::new(
                neutral.x + middle * (xyz.x - neutral.x),
                neutral.y,
                neutral.z + middle * (xyz.z - neutral.z),
            );
            match self.appearance(candidate) {
                Ok(value) => {
                    appearance = value;
                    inside = middle;
                }
                Err(_) => outside = middle,
            }
        }
        appearance
    }

    pub fn appearance_of_code(&self, code: Rgb) -> Ucs {
        appearance_of_encoded(self.lut_output(code))
    }
}

/// CAM16-UCS of an sRGB-encoded output.
pub fn appearance_of_encoded(encoded: Rgb) -> Ucs {
    let linear = Rgb::new(
        RgbSpace::Srgb.decode(encoded.r),
        RgbSpace::Srgb.decode(encoded.g),
        RgbSpace::Srgb.decode(encoded.b),
    );
    solve::ucs_of_xyz(RgbSpace::Srgb.rgb_linear_to_xyz(linear))
}

/// Tetrahedral interpolation on the stored grid, `r` fastest; `at` clamps to `[0, 1]`.
fn tetrahedral(lut: &LutData, at: [f64; 3]) -> [f64; 3] {
    let size = lut.size as usize;
    let scale = (size - 1) as f64;
    let mut base = [0_usize; 3];
    let mut f = [0.0_f64; 3];
    for axis in 0..3 {
        let x = at[axis].clamp(0.0, 1.0) * scale;
        let lower = (x.floor() as usize).min(size - 1);
        let lower = if lower + 1 < size { lower } else { size - 2 };
        base[axis] = lower;
        f[axis] = x - lower as f64;
    }
    let corner = |dr: usize, dg: usize, db: usize| {
        let index = 3 * ((base[0] + dr) + size * ((base[1] + dg) + size * (base[2] + db)));
        [
            lut.values[index],
            lut.values[index + 1],
            lut.values[index + 2],
        ]
    };
    let [fr, fg, fb] = f;
    let c000 = corner(0, 0, 0);
    let (a, wa, b, wb, c, wc) = if fr > fg {
        if fg > fb {
            (
                corner(1, 0, 0),
                fr,
                corner(1, 1, 0),
                fg,
                corner(1, 1, 1),
                fb,
            )
        } else if fr > fb {
            (
                corner(1, 0, 0),
                fr,
                corner(1, 0, 1),
                fb,
                corner(1, 1, 1),
                fg,
            )
        } else {
            (
                corner(0, 0, 1),
                fb,
                corner(1, 0, 1),
                fr,
                corner(1, 1, 1),
                fg,
            )
        }
    } else if fb > fg {
        (
            corner(0, 0, 1),
            fb,
            corner(0, 1, 1),
            fg,
            corner(1, 1, 1),
            fr,
        )
    } else if fb > fr {
        (
            corner(0, 1, 0),
            fg,
            corner(0, 1, 1),
            fb,
            corner(1, 1, 1),
            fr,
        )
    } else {
        (
            corner(0, 1, 0),
            fg,
            corner(1, 1, 0),
            fr,
            corner(1, 1, 1),
            fb,
        )
    };
    let mut out = [0.0_f64; 3];
    for channel in 0..3 {
        out[channel] = c000[channel]
            + wa * (a[channel] - c000[channel])
            + wb * (b[channel] - a[channel])
            + wc * (c[channel] - b[channel]);
    }
    out
}
