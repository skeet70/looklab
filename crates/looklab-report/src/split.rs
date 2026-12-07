// SPDX-License-Identifier: AGPL-3.0-or-later
//! Parameter splits the data do not identify, labelled where reports show them
//! (docs/02 §7).

use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorDrivenSplit {
    /// Neutral tint `N` against a body WB offset `ω`.
    WbTint,
}

impl PriorDrivenSplit {
    pub fn note(self) -> &'static str {
        match self {
            Self::WbTint => {
                "Prior-driven split: the data determine the neutral tint combined with the WB offset ω of each body. Except on the gauge-designated body, its division between N and ω is set by the priors."
            }
        }
    }
}
