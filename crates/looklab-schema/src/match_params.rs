// SPDX-License-Identifier: AGPL-3.0-or-later
//! Pinned body and realization parameters a published match bundle consumes (docs/04 §2).

use serde::{Deserialize, Serialize};

use crate::ids::{BodyId, ExposureModeKey};
use crate::model_subject::{BodyRealizationVersionId, ControlEpochId};
use crate::schema::{FirmwareRange, FirmwareVersion};

pub const MATCH_PARAMS_FORMAT: &str = "looklab-match-params/1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchParamsFormat {
    #[serde(rename = "looklab-match-params/1")]
    V1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchStage {
    Native,
    Published,
}

/// A validated, non-empty logical white-balance mode key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct WbModeKey(String);

impl WbModeKey {
    /// # Errors
    /// Empty or whitespace-bearing text.
    pub fn new(value: impl Into<String>) -> Result<Self, &'static str> {
        let value = value.into();
        if value.trim().is_empty() || value.chars().any(char::is_whitespace) {
            return Err("a white-balance mode key is non-empty and has no whitespace");
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for WbModeKey {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<WbModeKey> for String {
    fn from(value: WbModeKey) -> Self {
        value.0
    }
}

/// A firmware identity scoped to one body epoch.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FirmwareId {
    pub body: BodyId,
    pub epoch: ControlEpochId,
    pub version: FirmwareVersion,
}

impl FirmwareId {
    pub fn as_text(&self) -> String {
        format!(
            "{}@{}:{}",
            self.body,
            self.epoch.get(),
            self.version.as_str()
        )
    }

    /// # Errors
    /// Text that is not `body@epoch:version`.
    pub fn parse(text: &str) -> Result<Self, &'static str> {
        let (head, version) = text.rsplit_once(':').ok_or("firmware id needs a version")?;
        let (body, epoch) = head
            .rsplit_once('@')
            .ok_or("firmware id needs a body and epoch")?;
        Ok(Self {
            body: BodyId::new(body).map_err(|_| "firmware id has an invalid body")?,
            epoch: ControlEpochId::new(
                epoch
                    .parse()
                    .map_err(|_| "firmware id has an invalid epoch")?,
            ),
            version: version
                .parse()
                .map_err(|_| "firmware id has an invalid version")?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchTransform {
    pub version: u32,
    pub camera_to_xyz: [[f64; 3]; 3],
    /// `Δ` in [`looklab_body::Delta6`] order; the matrix already includes it.
    pub delta: [f64; 6],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExposureModeOffset {
    pub mode: ExposureModeKey,
    pub offset: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WbModeOffset {
    pub mode: WbModeKey,
    pub r: f64,
    pub b: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FirmwareOffset {
    pub firmware: FirmwareId,
    pub t_shift: f64,
    pub log_g_shift: f64,
}

/// Exactly one owner of a realization's effective firmware table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirmwareOwner {
    PinnedFamily,
    ConditionalRealization,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareBinding {
    pub owner: FirmwareOwner,
    pub reference: Option<FirmwareId>,
}

/// How matching serves one requested firmware version from a realization's table
/// (docs/02 §4.3, docs/04 §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirmwareComposition {
    /// The subject's reference firmware, at offset zero.
    Reference,
    /// A listed version with its own fitted offset.
    Fitted,
    /// A version inside the epoch's declared range that the table does not fit: it has no entry,
    /// or an entry of exactly zero that is not the table's known reference. It is served by the
    /// reference composition.
    Unmeasured,
}

/// One requested firmware version as matching serves it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ServedFirmware {
    pub composition: FirmwareComposition,
    /// The table entry's stored offset, applied as stored; `None` when the version has no entry.
    pub entry: Option<[f64; 2]>,
}

/// Body physics shared by every source sim of one `(body, epoch)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchParams {
    pub format: MatchParamsFormat,
    pub stage: MatchStage,
    pub body: BodyId,
    pub transform: MatchTransform,
    pub exposure: Vec<ExposureModeOffset>,
    pub wb: Vec<WbModeOffset>,
}

/// One source sim's realization and its native-family firmware offsets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchRealizationParams {
    pub format: MatchParamsFormat,
    pub realization: BodyRealizationVersionId,
    pub family: crate::model_subject::FamilyTargetId,
    pub version: u32,
    pub control_response_version: u32,
    pub clip_k: f64,
    pub firmware: Vec<FirmwareOffset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware_binding: Option<FirmwareBinding>,
}

impl MatchRealizationParams {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version == 0 || self.control_response_version == 0 {
            return Err("realization versions are zero");
        }
        self.validate_geometry()
    }

    /// A native-stage binding may exist without a fitted control response.
    pub fn validate_native(&self) -> Result<(), &'static str> {
        if self.version == 0 {
            return Err("realization version is zero");
        }
        self.validate_geometry()
    }

    fn validate_geometry(&self) -> Result<(), &'static str> {
        if !self.clip_k.is_finite() || self.clip_k <= 0.0 {
            return Err("realization clip is not positive");
        }
        if self
            .firmware
            .iter()
            .any(|entry| !entry.t_shift.is_finite() || !entry.log_g_shift.is_finite())
        {
            return Err("firmware offset is not finite");
        }
        if let Some(binding) = &self.firmware_binding {
            let scope = &self.realization.realization;
            let in_scope = |id: &FirmwareId| id.body == scope.body && id.epoch == scope.epoch;
            let mut ids = std::collections::BTreeSet::new();
            for entry in &self.firmware {
                if !in_scope(&entry.firmware) {
                    return Err("firmware entry names another body or epoch");
                }
                if !ids.insert(&entry.firmware) {
                    return Err("duplicate firmware entry");
                }
            }
            match &binding.reference {
                Some(reference) => {
                    if !in_scope(reference) {
                        return Err("firmware reference names another body or epoch");
                    }
                    match self
                        .firmware
                        .iter()
                        .find(|entry| &entry.firmware == reference)
                    {
                        Some(entry) if entry.t_shift != 0.0 || entry.log_g_shift != 0.0 => {
                            return Err("firmware reference offset is not zero");
                        }
                        None if !self.firmware.is_empty() => {
                            return Err("firmware table lacks its reference");
                        }
                        _ => {}
                    }
                }
                None if !self.firmware.is_empty() => {
                    return Err("firmware table has no reference");
                }
                None => {}
            }
        }
        Ok(())
    }

    /// Bound tables never supply an offset for an unobserved identity. In particular,
    /// a conditional realization requires an explicit selection even for a single entry.
    /// Unbound historical tables retain their original selection semantics.
    pub fn firmware_offset(
        &self,
        firmware: Option<&FirmwareId>,
    ) -> Result<Option<[f64; 2]>, &'static str> {
        if let Some(firmware) = firmware {
            let offset = self
                .firmware
                .iter()
                .find(|entry| &entry.firmware == firmware)
                .map(|entry| [entry.t_shift, entry.log_g_shift]);
            if offset.is_none() && self.firmware_binding.is_some() {
                return Err("firmware is absent from the effective realization table");
            }
            return Ok(offset);
        }
        if self
            .firmware_binding
            .as_ref()
            .is_some_and(|binding| binding.owner == FirmwareOwner::ConditionalRealization)
        {
            return Err("choose an exact firmware for the conditional realization");
        }
        match self.firmware.as_slice() {
            [] => Ok(None),
            [only] => Ok(Some([only.t_shift, only.log_g_shift])),
            _ => Err("several firmware offsets are pinned; choose one"),
        }
    }

    /// The reference firmware: the binding's reference, else the only zero-offset entry.
    pub fn firmware_reference(&self) -> Option<&FirmwareId> {
        if let Some(binding) = &self.firmware_binding {
            return binding.reference.as_ref();
        }
        let mut zero = self
            .firmware
            .iter()
            .filter(|entry| entry.t_shift == 0.0 && entry.log_g_shift == 0.0);
        match (zero.next(), zero.next()) {
            (Some(only), None) => Some(&only.firmware),
            _ => None,
        }
    }

    /// Serves `firmware` in the epoch whose declared range is `range`. A listed version keeps its
    /// stored offset; a version without an entry inside the range takes the reference composition
    /// and is unmeasured; a version outside the range has no prediction.
    pub fn serve_firmware(
        &self,
        firmware: &FirmwareId,
        range: &FirmwareRange,
    ) -> Result<ServedFirmware, &'static str> {
        let scope = &self.realization.realization;
        if firmware.body != scope.body || firmware.epoch != scope.epoch {
            return Err("firmware names another body or epoch");
        }
        if let Some(entry) = self
            .firmware
            .iter()
            .find(|entry| &entry.firmware == firmware)
        {
            let offset = [entry.t_shift, entry.log_g_shift];
            // An exact zero beside a known, different reference records no fitted state; a table
            // without a known reference gives every zero entry the reference composition.
            let composition = match self.firmware_reference() {
                Some(reference) if reference == firmware => FirmwareComposition::Reference,
                Some(_) if offset == [0.0, 0.0] => FirmwareComposition::Unmeasured,
                None if offset == [0.0, 0.0] => FirmwareComposition::Reference,
                _ => FirmwareComposition::Fitted,
            };
            return Ok(ServedFirmware {
                composition,
                entry: Some(offset),
            });
        }
        if range.contains(&firmware.version) {
            Ok(ServedFirmware {
                composition: FirmwareComposition::Unmeasured,
                entry: None,
            })
        } else {
            Err("firmware is outside the epoch's declared range")
        }
    }
}

impl MatchParams {
    pub fn validate(&self, body: &BodyId) -> Result<(), &'static str> {
        if &self.body != body {
            return Err("match params name another body");
        }
        if self.transform.version == 0
            || self
                .transform
                .camera_to_xyz
                .iter()
                .flatten()
                .any(|v| !v.is_finite())
        {
            return Err("match transform is not finite or unversioned");
        }
        if self.transform.delta.iter().any(|v| !v.is_finite()) {
            return Err("match transform delta is not finite");
        }
        if self.exposure.iter().any(|entry| !entry.offset.is_finite()) {
            return Err("exposure offset is not finite");
        }
        if self
            .wb
            .iter()
            .any(|entry| !entry.r.is_finite() || !entry.b.is_finite())
        {
            return Err("white-balance gain is not finite");
        }
        Ok(())
    }

    pub fn wb_offset(&self, mode: Option<&WbModeKey>) -> Result<[f64; 2], &'static str> {
        match (mode, self.wb.as_slice()) {
            (Some(mode), _) => Ok(self
                .wb
                .iter()
                .find(|entry| &entry.mode == mode)
                .map_or([0.0, 0.0], |entry| [entry.r, entry.b])),
            (None, []) => Ok([0.0, 0.0]),
            (None, [only]) => Ok([only.r, only.b]),
            (None, _) => Err("several white-balance modes are pinned; choose one"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BodyRealizationId, FamilyTargetId, LookId, RealizationVersion, SimKey, TargetVersion,
    };

    fn params() -> MatchRealizationParams {
        let target = FamilyTargetId {
            family: LookId::new("provia").unwrap(),
            version: TargetVersion::new(1).unwrap(),
        };
        let reference = FirmwareId::parse("fujifilm/x-t5@1:1.00").unwrap();
        MatchRealizationParams {
            format: MatchParamsFormat::V1,
            realization: BodyRealizationVersionId {
                realization: BodyRealizationId {
                    body: reference.body.clone(),
                    epoch: reference.epoch,
                    native_sim: SimKey::new("provia").unwrap(),
                },
                target: target.clone(),
                version: RealizationVersion::new(1).unwrap(),
            },
            family: target,
            version: 1,
            control_response_version: 1,
            clip_k: 0.03,
            firmware: vec![
                FirmwareOffset {
                    firmware: reference,
                    t_shift: 0.0,
                    log_g_shift: 0.0,
                },
                FirmwareOffset {
                    firmware: FirmwareId::parse("fujifilm/x-t5@1:1.01").unwrap(),
                    t_shift: 0.2,
                    log_g_shift: -0.1,
                },
            ],
            firmware_binding: None,
        }
    }

    #[test]
    fn legacy_json_preserves_singleton_and_missing_selection() {
        let mut params = params();
        params.firmware.remove(0);
        let bytes = serde_json::to_vec(&params).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("firmware_binding"));
        let decoded: MatchRealizationParams = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(serde_json::to_vec(&decoded).unwrap(), bytes);
        assert_eq!(decoded.firmware_offset(None), Ok(Some([0.2, -0.1])));
        let unseen = FirmwareId::parse("fujifilm/x-t5@1:2.00").unwrap();
        assert_eq!(decoded.firmware_offset(Some(&unseen)), Ok(None));
    }

    #[test]
    fn bound_table_requires_exact_scope_reference_and_selection() {
        let mut params = params();
        let reference = params.firmware[0].firmware.clone();
        let alternative = params.firmware[1].firmware.clone();
        params.firmware_binding = Some(FirmwareBinding {
            owner: FirmwareOwner::ConditionalRealization,
            reference: Some(reference.clone()),
        });
        assert!(params.validate().is_ok());
        let encoded = serde_json::to_vec(&params).unwrap();
        assert_eq!(
            serde_json::from_slice::<MatchRealizationParams>(&encoded).unwrap(),
            params
        );
        assert_eq!(params.firmware_offset(Some(&reference)), Ok(Some([0.0; 2])));
        assert_eq!(
            params.firmware_offset(Some(&alternative)),
            Ok(Some([0.2, -0.1]))
        );
        let unseen = FirmwareId::parse("fujifilm/x-t5@1:2.00").unwrap();
        assert!(params.firmware_offset(Some(&unseen)).is_err());
        assert!(params.firmware_offset(None).is_err());

        let mut invalid = params.clone();
        invalid.firmware.push(params.firmware[0].clone());
        assert!(invalid.validate().is_err());
        invalid = params.clone();
        invalid.firmware[1].firmware.epoch = ControlEpochId::new(2);
        assert!(invalid.validate_native().is_err());
        invalid = params.clone();
        invalid.firmware[0].t_shift = 0.1;
        assert!(invalid.validate().is_err());
        invalid = params.clone();
        invalid.firmware_binding.as_mut().unwrap().reference = Some(unseen);
        assert!(invalid.validate().is_err());
        invalid.firmware_binding.as_mut().unwrap().reference = None;
        assert!(invalid.validate().is_err());
        params.firmware.truncate(1);
        assert!(params.firmware_offset(None).is_err());
        params.firmware.clear();
        assert!(params.validate().is_ok());
        assert!(params.firmware_offset(Some(&reference)).is_err());
        assert!(params.firmware_offset(None).is_err());
        params.firmware_binding.as_mut().unwrap().reference =
            Some(FirmwareId::parse("fujifilm/x-m1@1:1.00").unwrap());
        assert!(params.validate().is_err());
    }

    fn range(from: &str, to: &str) -> FirmwareRange {
        FirmwareRange {
            from: from.parse().unwrap(),
            to: to.parse().unwrap(),
        }
    }

    #[test]
    fn serving_keeps_listed_offsets_and_serves_in_range_versions_unmeasured() {
        let params = params();
        let range = range("1.00", "1.50");
        let id = |text: &str| FirmwareId::parse(text).unwrap();
        assert_eq!(
            params.firmware_reference(),
            Some(&id("fujifilm/x-t5@1:1.00"))
        );
        assert_eq!(
            params.serve_firmware(&id("fujifilm/x-t5@1:1.00"), &range),
            Ok(ServedFirmware {
                composition: FirmwareComposition::Reference,
                entry: Some([0.0; 2]),
            })
        );
        assert_eq!(
            params.serve_firmware(&id("fujifilm/x-t5@1:1.01"), &range),
            Ok(ServedFirmware {
                composition: FirmwareComposition::Fitted,
                entry: Some([0.2, -0.1]),
            })
        );
        let unmeasured = Ok(ServedFirmware {
            composition: FirmwareComposition::Unmeasured,
            entry: None,
        });
        assert_eq!(
            params.serve_firmware(&id("fujifilm/x-t5@1:1.50"), &range),
            unmeasured
        );
        assert!(
            params
                .serve_firmware(&id("fujifilm/x-t5@1:1.51"), &range)
                .is_err()
        );
        assert!(
            params
                .serve_firmware(&id("fujifilm/x-t5@2:1.20"), &range)
                .is_err()
        );
        assert!(
            params
                .serve_firmware(&id("fujifilm/x-m1@1:1.20"), &range)
                .is_err()
        );

        let mut bound = params.clone();
        bound.firmware_binding = Some(FirmwareBinding {
            owner: FirmwareOwner::ConditionalRealization,
            reference: Some(id("fujifilm/x-t5@1:1.00")),
        });
        bound.validate().unwrap();
        assert!(
            bound
                .firmware_offset(Some(&id("fujifilm/x-t5@1:1.20")))
                .is_err()
        );
        assert_eq!(
            bound.serve_firmware(&id("fujifilm/x-t5@1:1.20"), &range),
            unmeasured
        );
        bound.firmware.push(FirmwareOffset {
            firmware: id("fujifilm/x-t5@1:1.10"),
            t_shift: 0.0,
            log_g_shift: 0.0,
        });
        bound.validate().unwrap();
        assert_eq!(
            bound.serve_firmware(&id("fujifilm/x-t5@1:1.10"), &range),
            Ok(ServedFirmware {
                composition: FirmwareComposition::Unmeasured,
                entry: Some([0.0; 2]),
            })
        );

        let mut ambiguous = params;
        ambiguous.firmware[1].t_shift = 0.0;
        ambiguous.firmware[1].log_g_shift = 0.0;
        assert_eq!(ambiguous.firmware_reference(), None);
        for version in ["fujifilm/x-t5@1:1.00", "fujifilm/x-t5@1:1.01"] {
            assert_eq!(
                ambiguous
                    .serve_firmware(&id(version), &range)
                    .map(|served| served.composition),
                Ok(FirmwareComposition::Reference),
                "{version}"
            );
        }
    }
}
