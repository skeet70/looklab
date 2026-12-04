// SPDX-License-Identifier: AGPL-3.0-or-later
//! Parameter splits the data do not identify, labelled where reports show them
//! (docs/02 §7).

use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorDrivenSplit {
    /// A shift of `T` along `s` against a body exposure offset `ξ`.
    ExposureTone,
    /// Neutral tint `N` against a body WB offset `ω`.
    WbTint,
}

impl PriorDrivenSplit {
    pub fn note(self) -> &'static str {
        match self {
            Self::ExposureTone => {
                "Prior-driven split: shifting the tone curve along s nearly matches a body exposure offset ξ. The data determine total exposure; its division between body exposure and tone shift is set by the priors."
            }
            Self::WbTint => {
                "Prior-driven split: the data determine the neutral tint combined with the WB offset ω of each body. Except on the gauge-designated body, its division between N and ω is set by the priors."
            }
        }
    }
}
