// SPDX-License-Identifier: AGPL-3.0-or-later
//! Pinned body and realization parameters a published match bundle consumes (docs/04 §2).

use serde::{Deserialize, Serialize};

use crate::ids::{BodyId, ExposureModeKey};
use crate::model_subject::{BodyRealizationVersionId, ControlEpochId};
use crate::schema::{EpochRanges, FirmwareVersion};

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
    /// What the fit established for this entry. Absent in tables written before typed states,
    /// which keep their original reading (docs/02 §4.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<FirmwareEntryState>,
}

/// A firmware table entry that carries a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FirmwareEntryState {
    /// The table's structural reference, at offset zero.
    Reference,
    /// A joint coordinate of the fit, with what the fit's training data resolved about it.
    Estimated { evidence: FirmwareEvidence },
}

/// What one estimated firmware arm rested on in the fit. It states the fit's training data only;
/// an independent check belongs to assessment records that reference these params by hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareEvidence {
    /// Independent native units (captures) of this version in the fit.
    pub native_units: u32,
    /// Native rows of this version that carried weight in the fit.
    pub retained_rows: u64,
    /// Independent units of the reference and of this version inside their common native-input
    /// support, where support includes each capture's EV and RAW white balance; absent where the
    /// fit does not compute it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_units: Option<[u32; 2]>,
    /// Data-only rank of the arm's two offset coordinates; absent where not computed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<u32>,
    /// The fit state `matched_units` and `rank` were evaluated at; absent where neither was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditioned_on: Option<EvidenceConditioning>,
    pub training_identification: TrainingIdentification,
}

/// What an arm's matched-support and rank results are conditional on (docs/02 §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceConditioning {
    /// The certified shared endpoint, with the Look, the body and every other realization held
    /// at their endpoint values: a conditional statement about this realization's data, not a
    /// joint one.
    EndpointLookHeld,
}

/// Whether the unit, matched-support and rank rules were met for the arm, and nothing more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TrainingIdentification {
    Resolved,
    NotResolved { reason: NotResolvedReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotResolvedReason {
    /// Every unit holding this version's photos also holds another version's, so no unit of
    /// this version is independent: the photos share a batch (contributor, camera and month)
    /// with the reference firmware's photos.
    SharedUnit,
    /// The version has one independent unit.
    SingleUnit,
    /// Fewer than two units of the reference or of the version share common support.
    NoMatchedSupport,
    /// The arm's two coordinates are not both identified by the data.
    RankDeficient,
    /// The fit path does not evaluate the matched-support and rank rules, or could not.
    NotEvaluated,
}

/// An observed version the fit gave no value; it carries no offset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareNotEstimated {
    pub firmware: FirmwareId,
    pub reason: NotEstimatedReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotEstimatedReason {
    /// The version's rows carried no weight in the fit.
    NoRowWeight,
    /// The version's rows were in the fit on a tag without a free arm.
    NoFreeArm,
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
    /// A version the table does not fit: it is listed as not estimated, it has no entry inside the
    /// epoch's declared range, or a legacy table records it as exactly zero beside a known,
    /// different reference. It is served by the reference composition.
    Unmeasured,
}

/// One requested firmware version as matching serves it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ServedFirmware {
    pub composition: FirmwareComposition,
    /// The table entry's stored offset, applied as stored; `None` when the version has no entry.
    pub entry: Option<[f64; 2]>,
    /// The fit's evidence for an estimated entry of a typed table.
    pub evidence: Option<FirmwareEvidence>,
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
    /// Observed versions without a value; typed tables only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub firmware_not_estimated: Vec<FirmwareNotEstimated>,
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
        if self.typed_firmware() {
            self.validate_typed_firmware()?;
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

    /// Whether the table records typed entry states (docs/02 §4.2).
    pub fn typed_firmware(&self) -> bool {
        self.firmware.iter().any(|entry| entry.state.is_some())
            || !self.firmware_not_estimated.is_empty()
    }

    fn validate_typed_firmware(&self) -> Result<(), &'static str> {
        let scope = &self.realization.realization;
        let in_scope = |id: &FirmwareId| id.body == scope.body && id.epoch == scope.epoch;
        let mut ids = std::collections::BTreeSet::new();
        let mut reference = None;
        for entry in &self.firmware {
            if !in_scope(&entry.firmware) {
                return Err("firmware entry names another body or epoch");
            }
            if !ids.insert(&entry.firmware) {
                return Err("duplicate firmware entry");
            }
            match entry.state {
                None => return Err("typed firmware table has an entry without a state"),
                Some(FirmwareEntryState::Reference) => {
                    if reference.replace(&entry.firmware).is_some() {
                        return Err("typed firmware table has more than one reference");
                    }
                    if entry.t_shift != 0.0 || entry.log_g_shift != 0.0 {
                        return Err("firmware reference offset is not zero");
                    }
                }
                Some(FirmwareEntryState::Estimated { evidence }) => {
                    // An estimate rests on rows; it may have no independent unit (`shared_unit`).
                    if evidence.retained_rows == 0 {
                        return Err("estimated firmware arm has no native rows");
                    }
                    if evidence.rank.is_some_and(|rank| rank > 2) {
                        return Err("firmware arm rank exceeds its two coordinates");
                    }
                }
            }
        }
        if !self.firmware.is_empty() && reference.is_none() {
            return Err("typed firmware table lacks its reference");
        }
        if let Some(binding) = &self.firmware_binding
            && binding.reference.as_ref() != reference
            && !self.firmware.is_empty()
        {
            return Err("firmware binding names another reference");
        }
        for entry in &self.firmware_not_estimated {
            if !in_scope(&entry.firmware) {
                return Err("firmware entry names another body or epoch");
            }
            if !ids.insert(&entry.firmware) {
                return Err("a firmware version appears in both lists or twice");
            }
        }
        Ok(())
    }

    /// The reference firmware: the typed reference entry, else the binding's reference, else the
    /// only zero-offset entry.
    pub fn firmware_reference(&self) -> Option<&FirmwareId> {
        if let Some(entry) = self
            .firmware
            .iter()
            .find(|entry| entry.state == Some(FirmwareEntryState::Reference))
        {
            return Some(&entry.firmware);
        }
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

    /// Serves `firmware` for this realization. A listed version keeps its stored offset. A
    /// version the table lists as not estimated, or that resolves to this realization's epoch
    /// (inside its declared range, or provisionally outside every range, docs/03), takes the
    /// reference composition and is unmeasured. A version that resolves to another epoch or to
    /// none has no prediction.
    pub fn serve_firmware(
        &self,
        firmware: &FirmwareId,
        epochs: &EpochRanges,
    ) -> Result<ServedFirmware, &'static str> {
        let scope = &self.realization.realization;
        if firmware.body != scope.body || firmware.epoch != scope.epoch {
            return Err("firmware names another body or epoch");
        }
        let unmeasured = ServedFirmware {
            composition: FirmwareComposition::Unmeasured,
            entry: None,
            evidence: None,
        };
        if let Some(entry) = self
            .firmware
            .iter()
            .find(|entry| &entry.firmware == firmware)
        {
            let offset = [entry.t_shift, entry.log_g_shift];
            let (composition, evidence) = match entry.state {
                Some(FirmwareEntryState::Reference) => (FirmwareComposition::Reference, None),
                Some(FirmwareEntryState::Estimated { evidence }) => {
                    (FirmwareComposition::Fitted, Some(evidence))
                }
                // An exact zero beside a known, different reference records no fitted state; a
                // table without a known reference gives every zero entry the reference composition.
                None => match self.firmware_reference() {
                    Some(reference) if reference == firmware => {
                        (FirmwareComposition::Reference, None)
                    }
                    Some(_) if offset == [0.0, 0.0] => (FirmwareComposition::Unmeasured, None),
                    None if offset == [0.0, 0.0] => (FirmwareComposition::Reference, None),
                    _ => (FirmwareComposition::Fitted, None),
                },
            };
            return Ok(ServedFirmware {
                composition,
                entry: Some(offset),
                evidence,
            });
        }
        if self
            .firmware_not_estimated
            .iter()
            .any(|entry| &entry.firmware == firmware)
            || epochs
                .resolve(&firmware.version)
                .is_some_and(|(epoch, _)| epoch == scope.epoch.get())
        {
            Ok(unmeasured)
        } else {
            Err("firmware resolves to another epoch or to none")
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
    use crate::schema::FirmwareRange;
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
                    state: None,
                },
                FirmwareOffset {
                    firmware: FirmwareId::parse("fujifilm/x-t5@1:1.01").unwrap(),
                    t_shift: 0.2,
                    log_g_shift: -0.1,
                    state: None,
                },
            ],
            firmware_binding: None,
            firmware_not_estimated: Vec::new(),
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

    /// Epoch 1 declares 1.00–1.50 and epoch 2 declares 2.00–2.99.
    fn ranges() -> EpochRanges {
        let range = |from: &str, to: &str| FirmwareRange {
            from: from.parse().unwrap(),
            to: to.parse().unwrap(),
        };
        EpochRanges::new(vec![(1, range("1.00", "1.50")), (2, range("2.00", "2.99"))])
    }

    #[test]
    fn serving_keeps_listed_offsets_and_serves_versions_resolving_here_unmeasured() {
        let params = params();
        let range = ranges();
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
                evidence: None,
            })
        );
        assert_eq!(
            params.serve_firmware(&id("fujifilm/x-t5@1:1.01"), &range),
            Ok(ServedFirmware {
                composition: FirmwareComposition::Fitted,
                entry: Some([0.2, -0.1]),
                evidence: None,
            })
        );
        let unmeasured = Ok(ServedFirmware {
            composition: FirmwareComposition::Unmeasured,
            entry: None,
            evidence: None,
        });
        assert_eq!(
            params.serve_firmware(&id("fujifilm/x-t5@1:1.50"), &range),
            unmeasured
        );
        // Between the two ranges: provisionally epoch 1, so served unmeasured.
        assert_eq!(
            params.serve_firmware(&id("fujifilm/x-t5@1:1.51"), &range),
            unmeasured
        );
        // Inside epoch 2's range: another epoch's version.
        assert!(
            params
                .serve_firmware(&id("fujifilm/x-t5@1:2.10"), &range)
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
            state: None,
        });
        bound.validate().unwrap();
        assert_eq!(
            bound.serve_firmware(&id("fujifilm/x-t5@1:1.10"), &range),
            Ok(ServedFirmware {
                composition: FirmwareComposition::Unmeasured,
                entry: Some([0.0; 2]),
                evidence: None,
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

    fn typed() -> MatchRealizationParams {
        let mut params = params();
        params.firmware_binding = Some(FirmwareBinding {
            owner: FirmwareOwner::ConditionalRealization,
            reference: Some(params.firmware[0].firmware.clone()),
        });
        params.firmware[0].state = Some(FirmwareEntryState::Reference);
        params.firmware[1].state = Some(FirmwareEntryState::Estimated {
            evidence: FirmwareEvidence {
                native_units: 1,
                retained_rows: 300,
                matched_units: Some([0, 0]),
                rank: None,
                conditioned_on: Some(EvidenceConditioning::EndpointLookHeld),
                training_identification: TrainingIdentification::NotResolved {
                    reason: NotResolvedReason::SingleUnit,
                },
            },
        });
        params.firmware_not_estimated = vec![FirmwareNotEstimated {
            firmware: FirmwareId::parse("fujifilm/x-t5@1:1.20").unwrap(),
            reason: NotEstimatedReason::NoRowWeight,
        }];
        params
    }

    #[test]
    fn typed_tables_validate_their_states_and_serve_without_a_fake_zero() {
        let params = typed();
        params.validate().unwrap();
        let encoded = serde_json::to_vec(&params).unwrap();
        assert_eq!(
            serde_json::from_slice::<MatchRealizationParams>(&encoded).unwrap(),
            params
        );
        let id = |text: &str| FirmwareId::parse(text).unwrap();
        // 1.20 resolves to epoch 2 here; the not-estimated version is still served as listed.
        let range = {
            let range = |from: &str, to: &str| FirmwareRange {
                from: from.parse().unwrap(),
                to: to.parse().unwrap(),
            };
            EpochRanges::new(vec![(1, range("1.00", "1.10")), (2, range("1.15", "1.99"))])
        };
        let served = params
            .serve_firmware(&id("fujifilm/x-t5@1:1.01"), &range)
            .unwrap();
        assert_eq!(served.composition, FirmwareComposition::Fitted);
        assert_eq!(served.entry, Some([0.2, -0.1]));
        assert_eq!(
            served.evidence.map(|e| e.training_identification),
            Some(TrainingIdentification::NotResolved {
                reason: NotResolvedReason::SingleUnit
            })
        );
        assert_eq!(
            params.serve_firmware(&id("fujifilm/x-t5@1:1.20"), &range),
            Ok(ServedFirmware {
                composition: FirmwareComposition::Unmeasured,
                entry: None,
                evidence: None,
            })
        );
        assert!(
            params
                .firmware_offset(Some(&id("fujifilm/x-t5@1:1.20")))
                .is_err()
        );
        // A reader without the not-estimated list sees the version as absent.
        let mut old_reader: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        old_reader
            .as_object_mut()
            .unwrap()
            .remove("firmware_not_estimated");
        assert!(!old_reader.to_string().contains("1.20"));

        let invalid = |edit: &dyn Fn(&mut MatchRealizationParams)| {
            let mut params = typed();
            edit(&mut params);
            params.validate()
        };
        assert!(invalid(&|p| p.firmware[1].state = None).is_err());
        assert!(invalid(&|p| p.firmware[1].state = Some(FirmwareEntryState::Reference)).is_err());
        assert!(
            invalid(&|p| {
                p.firmware.remove(0);
            })
            .is_err()
        );
        assert!(invalid(&|p| p.firmware[0].t_shift = 0.1).is_err());
        assert!(
            invalid(&|p| p.firmware_not_estimated[0].firmware = p.firmware[1].firmware.clone())
                .is_err()
        );
        assert!(
            invalid(&|p| {
                let duplicate = p.firmware_not_estimated[0].clone();
                p.firmware_not_estimated.push(duplicate);
            })
            .is_err()
        );
        assert!(
            invalid(&|p| {
                if let Some(FirmwareEntryState::Estimated { evidence }) = &mut p.firmware[1].state {
                    evidence.retained_rows = 0;
                }
            })
            .is_err()
        );
        let shared = invalid(&|p| {
            if let Some(FirmwareEntryState::Estimated { evidence }) = &mut p.firmware[1].state {
                evidence.native_units = 0;
                evidence.training_identification = TrainingIdentification::NotResolved {
                    reason: NotResolvedReason::SharedUnit,
                };
            }
        });
        assert_eq!(
            shared,
            Ok(()),
            "an arm whose photos share a batch still rests on rows"
        );
        assert!(
            invalid(&|p| {
                p.firmware_binding.as_mut().unwrap().reference =
                    Some(p.firmware[1].firmware.clone())
            })
            .is_err()
        );
    }
}
