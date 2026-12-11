// SPDX-License-Identifier: AGPL-3.0-or-later

use looklab_color::ucs::Ucs;
use looklab_color::{Mat3, Xyz};
use looklab_model::file::{ExposureOriginSd, ExposureOriginSetId};
use looklab_model::realization::{
    ControlResponseModel, ControlValue, ExposureInput, ExposureStep, Realization, Settings, realize,
};
use looklab_model::{Look, LookInput};
use looklab_schema::{
    ControlKey, ControlSchema, EpochRanges, FirmwareComposition, FirmwareId, FirmwareRange,
    MatchParams, MatchRealizationParams, OutputEncoding, ServedFirmware, SimKey, WbModeKey,
};

use crate::covariance::{ControlCovariance, CovarianceGroup, SparseDelta};
use crate::error::{MatchError, Result};
use crate::metric::{OutputPin, ScoringMetric};

#[derive(Clone, Debug)]
pub struct MatchModel {
    pub base_look: Look,
    pub crm: ControlResponseModel,
    pub(crate) fixed_exposure: Vec<ExposureStep>,
    pub transform: Mat3,
    pub(crate) inverse: Mat3,
    pub covariance: Option<ControlCovariance>,
    pub exposure_origin_sd: Option<ExposureOriginSd>,
    pub exposure_origin_set: Option<ExposureOriginSetId>,
    pub(crate) weights: Option<std::sync::Arc<looklab_schema::BundleWeights>>,
    pub groups: Vec<CovarianceGroup>,
    pub input_transform_version: u32,
    pub realization_params_version: u32,
    pub output_encoding: OutputEncoding,
    pub params: Option<MatchParams>,
    pub realization: Option<MatchRealizationParams>,
    pub wb_mode: Option<WbModeKey>,
    pub firmware: Option<FirmwareId>,
    /// The requester stated a version in the epoch's range that is not measured; with no
    /// `firmware`, the version itself was not given.
    pub firmware_unmeasured: bool,
    /// The epoch's declared firmware range.
    pub(crate) firmware_range: FirmwareRange,
    /// Every epoch's declared range, which places a version outside them all.
    pub(crate) epoch_ranges: EpochRanges,
}

impl MatchModel {
    pub(crate) fn objective_groups(&self) -> &[CovarianceGroup] {
        if self.covariance.is_none() {
            &[]
        } else {
            &self.groups
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        schema: &ControlSchema,
        base_look: Look,
        crm: ControlResponseModel,
        transform: Mat3,
        covariance: Option<ControlCovariance>,
        input_transform_version: u32,
        realization_params_version: u32,
        output_encoding: OutputEncoding,
    ) -> Result<Self> {
        crm.validate()
            .map_err(|error| MatchError::Schema(error.to_string()))?;
        let epoch = schema
            .epochs
            .iter()
            .find(|epoch| epoch.id == crm.epoch)
            .ok_or(MatchError::UnknownEpoch(crm.epoch))?;
        let fixed_exposure = ExposureStep::from_controls(&epoch.controls)
            .map_err(|error| MatchError::Schema(error.to_string()))?;
        let inverse = transform.inverse().ok_or(MatchError::SingularTransform)?;
        let groups = match &covariance {
            Some(covariance) => covariance.groups(&base_look, &crm)?,
            None => ControlCovariance::prior_groups(&base_look, &crm),
        };
        Ok(Self {
            base_look,
            crm,
            fixed_exposure,
            transform,
            inverse,
            covariance,
            exposure_origin_sd: None,
            exposure_origin_set: None,
            weights: None,
            groups,
            input_transform_version,
            realization_params_version,
            output_encoding,
            params: None,
            realization: None,
            wb_mode: None,
            firmware: None,
            firmware_unmeasured: false,
            firmware_range: epoch.firmware.clone(),
            epoch_ranges: schema.epoch_ranges(),
        })
    }

    pub fn response_covariance_absence(
        &self,
        settings: &Settings,
    ) -> Option<looklab_model::file::ResponseCovarianceAbsence> {
        match &self.covariance {
            Some(covariance) => covariance.absence(&self.crm, settings),
            None => Some(looklab_model::file::ResponseCovarianceAbsence::NotComputed),
        }
    }

    pub fn with_exposure_origin_sd(mut self, sd: Option<ExposureOriginSd>) -> Self {
        self.exposure_origin_sd = sd;
        self
    }

    pub fn with_exposure_origin_set(mut self, set: Option<ExposureOriginSetId>) -> Self {
        self.exposure_origin_set = set;
        self
    }

    pub fn with_weights(mut self, weights: Option<looklab_schema::BundleWeights>) -> Result<Self> {
        if weights.as_ref().is_some_and(|weights| !weights.valid()) {
            return Err(MatchError::Schema("invalid camera weight basis".to_owned()));
        }
        self.weights = weights.map(std::sync::Arc::new);
        Ok(self)
    }

    pub fn probe_discrepancy(
        &self,
        probe: &looklab_model::Probe,
    ) -> Option<&looklab_schema::WeightCell> {
        let weights = self.weights.as_ref()?;
        let cell = crate::domain::AssessedDomain::cell_of(probe)?;
        weights.basis.cell(self.output_encoding, &cell)
    }

    pub fn weight_basis_counts(
        &self,
        target: &crate::target::PreparedTarget<'_>,
    ) -> looklab_schema::WeightBasisCounts {
        use looklab_schema::WeightEvidence;
        let mut counts = looklab_schema::WeightBasisCounts::default();
        if self.weights.as_ref().is_none_or(|weights| {
            !weights
                .basis
                .by_encoding
                .contains_key(&self.output_encoding)
        }) {
            return looklab_schema::WeightBasisCounts {
                unassessed: target.supported.len(),
                ..Default::default()
            };
        }
        for &index in &target.supported {
            match self
                .probe_discrepancy(&target.probes.probes[index])
                .map(|cell| cell.evidence)
            {
                Some(WeightEvidence::OwnReport(_)) => counts.own += 1,
                Some(WeightEvidence::FamilyTransfer) => counts.transfer += 1,
                None => counts.unassessed += 1,
            }
        }
        counts
    }

    pub fn with_params(mut self, params: MatchParams) -> Result<Self> {
        let transform = Mat3(params.transform.camera_to_xyz);
        self.inverse = transform.inverse().ok_or(MatchError::SingularTransform)?;
        self.transform = transform;
        self.params = Some(params);
        Ok(self)
    }

    pub fn with_realization(mut self, realization: MatchRealizationParams) -> Self {
        self.realization_params_version = realization.version;
        self.realization = Some(realization);
        self
    }

    pub fn with_modes(mut self, wb_mode: Option<WbModeKey>, firmware: Option<FirmwareId>) -> Self {
        self.wb_mode = wb_mode;
        self.firmware = firmware;
        self
    }

    /// Marks the requested version as unmeasured in the epoch's range (docs/04 §2).
    pub fn with_unmeasured_firmware(mut self, unmeasured: bool) -> Self {
        self.firmware_unmeasured = unmeasured;
        self
    }

    pub fn firmware_range(&self) -> &FirmwareRange {
        &self.firmware_range
    }

    /// How the realization serves the requested firmware; `None` when no realization is pinned
    /// or no version was requested.
    ///
    /// # Errors
    /// A version that resolves to another epoch or to none, a version of another body, or a
    /// measured version requested as unmeasured.
    pub fn served_firmware(&self) -> Result<Option<ServedFirmware>> {
        let Some(realization) = &self.realization else {
            return Ok(None);
        };
        match &self.firmware {
            Some(firmware) => {
                let served = realization
                    .serve_firmware(firmware, &self.epoch_ranges)
                    .map_err(|error| MatchError::Schema(error.to_owned()))?;
                if self.firmware_unmeasured && served.composition != FirmwareComposition::Unmeasured
                {
                    return Err(MatchError::Schema(format!(
                        "firmware {} is measured, not an unmeasured version",
                        firmware.version.as_str()
                    )));
                }
                Ok(Some(served))
            }
            None if self.firmware_unmeasured => Ok(Some(ServedFirmware {
                composition: FirmwareComposition::Unmeasured,
                entry: None,
                evidence: None,
            })),
            None => Ok(None),
        }
    }

    pub fn sim(&self) -> &SimKey {
        &self.crm.base_sim
    }

    pub fn version(&self) -> u32 {
        self.crm.version
    }

    pub(crate) fn has_fixed_exposure(&self, key: &ControlKey) -> bool {
        self.fixed_exposure.iter().any(|step| &step.key == key)
    }

    pub(crate) fn fixed_exposure_ev(&self, settings: &Settings) -> f64 {
        ExposureInput::Scene(&self.fixed_exposure).ev(&[], settings)
    }

    fn exposure_offset(
        crm: &ControlResponseModel,
        params: &MatchParams,
        settings: &Settings,
    ) -> f64 {
        let mut total = 0.0;
        for entry in &params.exposure {
            for mode in &crm.exposure.modes {
                if let ControlValue::Enum(value) = &mode.value
                    && value.as_str() == entry.mode.as_str()
                    && settings.get(&mode.control) == Some(&mode.value)
                {
                    total += entry.offset;
                }
            }
        }
        total
    }

    pub fn realized_look(&self) -> Result<Look> {
        let mut look = self.base_look.clone();
        if let Some(realization) = &self.realization {
            // A listed version applies its stored offset; an unmeasured in-range version takes
            // the reference composition, which is the base Look itself.
            let offset = match self.served_firmware()? {
                Some(served) => served.entry,
                None => realization
                    .firmware_offset(None)
                    .map_err(|error| MatchError::Schema(error.to_owned()))?,
            };
            if let Some(offset) = offset {
                look = looklab_fit::firmware_look(&look, offset);
            }
            look.clip.k = realization.clip_k;
        }
        Ok(look)
    }

    /// Body exposure/WB offsets as `(log R vs G, log B vs G)` and EV.
    pub fn body_offsets(&self, settings: &Settings) -> Result<([f64; 2], f64)> {
        let Some(params) = &self.params else {
            return Ok(([0.0, 0.0], 0.0));
        };
        let wb = params
            .wb_offset(self.wb_mode.as_ref())
            .map_err(|error| MatchError::Schema(error.to_owned()))?;
        Ok((wb, Self::exposure_offset(&self.crm, params, settings)))
    }

    pub fn realize(&self, settings: &Settings) -> Result<Realization> {
        self.realize_input(settings, ExposureInput::Scene(&self.fixed_exposure))
    }

    pub fn realize_captured(&self, settings: &Settings) -> Result<Realization> {
        self.realize_input(settings, ExposureInput::CapturedRaw)
    }

    fn realize_input(&self, settings: &Settings, input: ExposureInput<'_>) -> Result<Realization> {
        let look = self.realized_look()?;
        let mut realization = realize(&look, Some(&self.crm), settings, input)
            .map_err(|error| MatchError::Schema(error.to_string()))?;
        let (wb, exposure) = self.body_offsets(settings)?;
        realization.exposure_ev += exposure;
        realization.wb_gain[0] *= libm::exp(wb[0]);
        realization.wb_gain[2] *= libm::exp(wb[1]);
        Ok(realization)
    }

    pub fn output_pin(&self, realization: &Realization) -> OutputPin {
        self.output_pin_for_look(&realization.look)
    }

    pub fn output_pin_for_look(&self, look: &Look) -> OutputPin {
        OutputPin {
            encoding: self.output_encoding,
            clip_k: look.clip.k,
        }
    }

    pub fn input_xyz(&self, realization: &Realization, xyz: Xyz) -> Xyz {
        let camera = self.inverse.mul_vec(xyz.to_array());
        let exposure = libm::pow(2.0, realization.exposure_ev);
        let gains = [
            realization.wb_gain[0] * exposure,
            realization.wb_gain[1] * exposure,
            realization.wb_gain[2] * exposure,
        ];
        Xyz::from_array(self.transform.mul_vec([
            camera[0] * gains[0],
            camera[1] * gains[1],
            camera[2] * gains[2],
        ]))
    }

    pub fn pre_clip_ucs(
        &self,
        realization: &Realization,
        xyz: Xyz,
        extra_wb: [f64; 2],
        extra_exposure: f64,
    ) -> Ucs {
        let camera = self.inverse.mul_vec(xyz.to_array());
        let exposure = libm::pow(2.0, realization.exposure_ev + extra_exposure);
        let gains = [
            realization.wb_gain[0] * libm::exp(extra_wb[0]) * exposure,
            realization.wb_gain[1] * exposure,
            realization.wb_gain[2] * libm::exp(extra_wb[1]) * exposure,
        ];
        let input = Xyz::from_array(self.transform.mul_vec([
            camera[0] * gains[0],
            camera[1] * gains[1],
            camera[2] * gains[2],
        ]));
        realization.look.eval(input)
    }

    pub fn scored_ucs(&self, metric: ScoringMetric, realization: &Realization, xyz: Xyz) -> Ucs {
        self.scored_ucs_shifted(metric, realization, xyz, [0.0, 0.0], 0.0)
    }

    pub fn scored_ucs_shifted(
        &self,
        metric: ScoringMetric,
        realization: &Realization,
        xyz: Xyz,
        extra_wb: [f64; 2],
        extra_exposure: f64,
    ) -> Ucs {
        let pre = self.pre_clip_ucs(realization, xyz, extra_wb, extra_exposure);
        match metric {
            ScoringMetric::LegacyPreClipV1 => pre,
            ScoringMetric::RenderedPostClipV1 => self.output_pin(realization).render(pre),
        }
    }

    pub(crate) fn try_scored_ucs_shifted(
        &self,
        metric: ScoringMetric,
        realization: &Realization,
        xyz: Xyz,
        extra_wb: [f64; 2],
        extra_exposure: f64,
    ) -> Option<Ucs> {
        let pre = self.pre_clip_ucs(realization, xyz, extra_wb, extra_exposure);
        match metric {
            ScoringMetric::LegacyPreClipV1 => Some(pre),
            ScoringMetric::RenderedPostClipV1 => self.output_pin(realization).try_render(pre),
        }
    }

    pub fn predict_pre_clip(&self, settings: &Settings, xyz: Xyz) -> Result<Ucs> {
        let realization = self.realize(settings)?;
        Ok(self.pre_clip_ucs(&realization, xyz, [0.0, 0.0], 0.0))
    }

    pub fn render(&self, settings: &Settings, xyz: Xyz) -> Result<Ucs> {
        let realization = self.realize(settings)?;
        Ok(self.scored_ucs(ScoringMetric::RenderedPostClipV1, &realization, xyz))
    }

    pub fn scene_from_camera(&self, rgb: [f64; 3]) -> Xyz {
        Xyz::from_array(self.transform.mul_vec(rgb))
    }

    pub fn camera_from_scene(&self, xyz: Xyz) -> [f64; 3] {
        self.inverse.mul_vec(xyz.to_array())
    }

    pub fn camera_from_xyz(&self, realization: &Realization, xyz: Xyz) -> [f64; 3] {
        let camera = self.inverse.mul_vec(xyz.to_array());
        let exposure = libm::pow(2.0, realization.exposure_ev);
        [
            camera[0] / (realization.wb_gain[0] * exposure),
            camera[1] / (realization.wb_gain[1] * exposure),
            camera[2] / (realization.wb_gain[2] * exposure),
        ]
    }

    pub fn xyz_from_camera(&self, realization: &Realization, rgb: [f64; 3]) -> Xyz {
        let exposure = libm::pow(2.0, realization.exposure_ev);
        Xyz::from_array(self.transform.mul_vec([
            rgb[0] * realization.wb_gain[0] * exposure,
            rgb[1] * realization.wb_gain[1] * exposure,
            rgb[2] * realization.wb_gain[2] * exposure,
        ]))
    }

    pub fn value_row(
        &self,
        key: &ControlKey,
        value: &ControlValue,
    ) -> Result<(SparseDelta, [f64; 2], f64)> {
        let mut single = Settings::new();
        single.set(key.clone(), value.clone());
        let (delta, wb) = self.crm.delta(&single);
        let entries = delta.coefficient_entries(&self.base_look);
        let exposure =
            ExposureInput::Scene(&self.fixed_exposure).ev(&self.crm.exposure.modes, &single);
        Ok((SparseDelta::from_entries(entries), wb, exposure))
    }

    pub(crate) fn params_exposure_offset(&self, key: &ControlKey, value: &ControlValue) -> f64 {
        let Some(params) = &self.params else {
            return 0.0;
        };
        let mut single = Settings::new();
        single.set(key.clone(), value.clone());
        Self::exposure_offset(&self.crm, params, &single)
    }

    pub fn coefficient_jacobian(
        &self,
        realization: &Realization,
        xyz: Xyz,
    ) -> Vec<looklab_model::CoefTerm> {
        let input = LookInput::new(self.input_xyz(realization, xyz));
        realization.look.coef_jacobian(&input)
    }

    pub fn value_weight(&self, key: &ControlKey, value: &ControlValue, settings: &Settings) -> f64 {
        self.crm
            .value_weights(key, settings)
            .into_iter()
            .find(|(entry, _)| entry == value)
            .map(|(_, weight)| weight)
            .unwrap_or(0.0)
    }

    pub fn scaled(&self, factor: f64) -> Self {
        let mut crm = self.crm.clone();
        for control in &mut crm.controls {
            for value in &mut control.values {
                for layer in &mut value.delta.layers {
                    for (_, coefficient) in &mut layer.entries {
                        *coefficient *= factor;
                    }
                }
            }
        }
        for control in &mut crm.wb.controls {
            for value in &mut control.values {
                value.log_gain[0] *= factor;
                value.log_gain[1] *= factor;
            }
        }
        Self {
            base_look: self.base_look.clone(),
            crm,
            fixed_exposure: self.fixed_exposure.clone(),
            transform: self.transform,
            inverse: self.inverse,
            covariance: self.covariance.clone(),
            exposure_origin_sd: self.exposure_origin_sd,
            exposure_origin_set: self.exposure_origin_set,
            weights: self.weights.clone(),
            groups: self.groups.clone(),
            input_transform_version: self.input_transform_version,
            realization_params_version: self.realization_params_version,
            output_encoding: self.output_encoding,
            params: self.params.clone(),
            realization: self.realization.clone(),
            wb_mode: self.wb_mode.clone(),
            firmware: self.firmware.clone(),
            firmware_unmeasured: self.firmware_unmeasured,
            firmware_range: self.firmware_range.clone(),
            epoch_ranges: self.epoch_ranges.clone(),
        }
    }

    pub fn with_crm(&self, crm: ControlResponseModel) -> Result<Self> {
        crm.validate()
            .map_err(|error| MatchError::Schema(error.to_string()))?;
        let groups = match &self.covariance {
            Some(covariance) => covariance.groups(&self.base_look, &crm)?,
            None => ControlCovariance::prior_groups(&self.base_look, &crm),
        };
        Ok(Self {
            base_look: self.base_look.clone(),
            crm,
            fixed_exposure: self.fixed_exposure.clone(),
            transform: self.transform,
            inverse: self.inverse,
            covariance: self.covariance.clone(),
            exposure_origin_sd: self.exposure_origin_sd,
            exposure_origin_set: self.exposure_origin_set,
            weights: self.weights.clone(),
            groups,
            input_transform_version: self.input_transform_version,
            realization_params_version: self.realization_params_version,
            output_encoding: self.output_encoding,
            params: self.params.clone(),
            realization: self.realization.clone(),
            wb_mode: self.wb_mode.clone(),
            firmware: self.firmware.clone(),
            firmware_unmeasured: self.firmware_unmeasured,
            firmware_range: self.firmware_range.clone(),
            epoch_ranges: self.epoch_ranges.clone(),
        })
    }

    pub fn realization_module_version() -> &'static str {
        "looklab-model/realization/1"
    }
}
