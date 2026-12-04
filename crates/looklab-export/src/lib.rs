// SPDX-License-Identifier: AGPL-3.0-or-later
//! Software interface profiles, LUT baking, pipeline simulation and writers.
//!
//! The bake realizes docs/04 §7: `F = Downstream⁻¹ ∘ OutputEncode ∘ CAM16UCS⁻¹ ∘
//! L ∘ ToSceneXYZ_{P,B}(T) ∘ Decode_P`. An artifact value is linear RGB in the
//! downstream output primaries.

pub mod artifact;
pub mod bake;
pub mod camera;
pub mod card;
pub mod cct;
pub mod downstream;
pub mod error;
pub mod lut_explain;
pub mod lut_look;
pub mod native;
pub mod quantize;
pub mod sim;
pub mod writer;

mod serde_names;

pub use artifact::{Artifact, Curve1d, Lut3d, MAX_LUT_SIZE, Matrix3x3, Shaper1d};
pub use bake::{
    ArtifactAtCct, BakeIlluminant, BakeOutput, Baker, InsertionSpec, ShaperParams, baked_layers,
    baked_look,
};
pub use camera::{DngInputTransform, InputTransform};
pub use card::{
    Card, CardError, CardMeta, CardOptions, CardSections, CardStatus, FitRecord, Grid, GridSide,
    InputSpace, Meta, OutputSpace as CardOutputSpace, SectionInfo, Semantics, Shaper, Viewing,
    WbPolicy as CardWbPolicy, card_status, read_card, write_card, write_card_sections,
};
pub use cct::{BAKE_CCTS, CctK};
pub use downstream::{
    DownstreamModel, OutputSpace, RenderableAppearance, TargetOutput, Transfer, checked_appearance,
    in_gamut, perceptual_clip, ucs_to_xyz,
};
pub use error::{ExportError, Result};
pub use looklab_schema::{Format, InsertionPoint, Interpolation, Precision};
pub use lut_explain::{ExplanationOptions, LayeredExplanation, explain_lut_look};
pub use lut_look::{
    DeltaSummary, LutLookError, LutLookImport, LutLookOptions, definition_delta, import_lut_look,
    lut_data_from_cube,
};
pub use native::{NativeDocument, read_native_json, write_native_json};
pub use sim::{CctReport, DeltaStats, Support, ValidationReport, validate};
pub use writer::{
    Cube1dFile, CubeFile, cube_files, hald_level, read_cube, read_cube_1d, read_haldclut,
    write_cube, write_cube_1d, write_haldclut, written_bytes,
};
