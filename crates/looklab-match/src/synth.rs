// SPDX-License-Identifier: AGPL-3.0-or-later

use looklab_color::ucs::{Ucs, UcsSpace, ucs_to_jmh};
use looklab_color::{Mat3, RgbSpace, Xyz};
use looklab_model::realization::{
    ControlResponseModel, ControlSupport, ControlValue, Delta, LayerDelta, LayerKind, Settings,
    Support,
};
use looklab_model::solve::reference_model;
use looklab_model::{Look, ProbeSet};
use looklab_samples::{
    InputSpace, OutputSpace, PrepParamsHash, PrepVersion, PriorTransformVersion, SampleFlags,
    SampleHeader, SampleSet,
};
use looklab_schema::{ControlKey, ControlSchema, OutputEncoding, SimKey};
use rand_chacha::ChaCha12Rng;
use rand_chacha::rand_core::{RngCore, SeedableRng};

use crate::error::{MatchError, Result};
use crate::metric::{OutputPin, TargetAppearance};
use crate::model::MatchModel;
use crate::settings::Plan;
use crate::target::TargetFunction;

pub const SYNTH_SCHEMA: &str = include_str!("../../../data/bodies/fujifilm-x-t5.yaml");
pub const SYNTH_SIM: &str = "classic_chrome";

pub struct SyntheticBody {
    pub model: MatchModel,
    pub settings: Settings,
}

impl SyntheticBody {
    pub fn target(&self) -> RealizationTarget {
        RealizationTarget {
            model: self.model.clone(),
            settings: self.settings.clone(),
        }
    }

    pub fn degraded(&self, factor: f64) -> Self {
        Self {
            model: self.model.scaled(factor),
            settings: self.settings.clone(),
        }
    }

    pub fn appearance(&self) -> TargetAppearance {
        TargetAppearance::Rendered(
            OutputPin::new(OutputEncoding::Srgb, self.model.base_look.clip.k)
                .expect("synthetic clip is valid"),
        )
    }
}

pub struct RealizationTarget {
    pub model: MatchModel,
    pub settings: Settings,
}

impl TargetFunction for RealizationTarget {
    fn predict(&self, xyz: Xyz) -> Ucs {
        self.model
            .predict_pre_clip(&self.settings, xyz)
            .expect("synthetic control-response model is valid")
    }
}

pub fn schema() -> ControlSchema {
    looklab_schema::validate_control_schema(SYNTH_SCHEMA).expect("example schema is valid")
}

pub fn plan() -> Plan {
    Plan::new(&schema(), 1).expect("example epoch exists")
}

pub fn probes() -> ProbeSet {
    looklab_model::probes::v1()
}

pub fn transform() -> Mat3 {
    RgbSpace::AdobeRgb.to_xyz_matrix()
}

pub fn body(seed: u64) -> Result<SyntheticBody> {
    let sim = SimKey::new(SYNTH_SIM).map_err(|error| MatchError::Schema(error.to_string()))?;
    body_for_sim(seed, &sim)
}

pub fn identifiable_body(seed: u64) -> Result<SyntheticBody> {
    let sim = SimKey::new(SYNTH_SIM).map_err(|error| MatchError::Schema(error.to_string()))?;
    identifiable_body_for_sim(seed, &sim)
}

/// [`body_for_sim`] with each control's responses linear in value strength, limited to
/// [`LayerKind::fitted_features`], and evidence at every value.
pub fn identifiable_body_for_sim(seed: u64, sim: &SimKey) -> Result<SyntheticBody> {
    let mut body = body_for_sim(seed, sim)?;
    complete_response_curves(&mut body)?;
    for control in &mut body.model.crm.controls {
        for value in &mut control.values {
            for layer in &mut value.delta.layers {
                let fitted = layer.layer.fitted_features();
                layer
                    .entries
                    .retain(|(feature, _)| fitted.contains(feature));
            }
        }
    }
    let plan = plan();
    for control in &mut body.model.crm.support.controls {
        if let Some(&index) = plan.by_key.get(&control.key) {
            control.observed = plan.domains[index].values.clone();
        }
    }
    Ok(body)
}

fn complete_response_curves(body: &mut SyntheticBody) -> Result<()> {
    let plan = plan();
    for control in &mut body.model.crm.controls {
        let Some(&index) = plan.by_key.get(&control.key) else {
            continue;
        };
        let selected = body
            .settings
            .get(&control.key)
            .cloned()
            .unwrap_or_else(|| control.default.clone());
        let Some(selected_response) = control
            .values
            .iter()
            .find(|response| response.value == selected)
        else {
            continue;
        };
        if selected_response.delta.layers.is_empty() {
            continue;
        }
        let selected_strength = value_strength(&plan, index, &selected);
        if selected_strength == 0.0 {
            continue;
        }
        let selected_delta = selected_response.delta.clone();
        for response in &mut control.values {
            let strength = value_strength(&plan, index, &response.value);
            response.delta = scale_delta(&selected_delta, strength / selected_strength);
        }
    }
    for control in &mut body.model.crm.wb.controls {
        let Some(&index) = plan.by_key.get(&control.key) else {
            continue;
        };
        let selected = body
            .settings
            .get(&control.key)
            .cloned()
            .unwrap_or_else(|| control.default.clone());
        let Some(selected_response) = control
            .values
            .iter()
            .find(|response| response.value == selected)
        else {
            continue;
        };
        if selected_response.log_gain == [0.0, 0.0] {
            continue;
        }
        let selected_strength = value_strength(&plan, index, &selected);
        if selected_strength == 0.0 {
            continue;
        }
        let selected_gain = selected_response.log_gain;
        for response in &mut control.values {
            let strength = value_strength(&plan, index, &response.value);
            let ratio = strength / selected_strength;
            response.log_gain = [selected_gain[0] * ratio, selected_gain[1] * ratio];
        }
    }
    Ok(())
}

fn value_strength(plan: &Plan, control: usize, value: &ControlValue) -> f64 {
    let domain = &plan.domains[control];
    let index = domain
        .index_of(value)
        .expect("control value belongs to the plan domain");
    match (value, domain.default_value()) {
        (ControlValue::Step(value), ControlValue::Step(default)) => (*value - *default) as f64,
        _ => index as f64 - domain.default as f64,
    }
}

fn scale_delta(delta: &Delta, factor: f64) -> Delta {
    let mut scaled = delta.clone();
    for layer in &mut scaled.layers {
        for (_, coefficient) in &mut layer.entries {
            *coefficient *= factor;
        }
    }
    scaled
}

pub fn body_for_sim(seed: u64, sim: &SimKey) -> Result<SyntheticBody> {
    let schema = schema();
    let plan = plan();
    let mut rng = ChaCha12Rng::seed_from_u64(seed);
    let base_look = looklab_fit::synth::truth_look(seed);
    let mut crm = ControlResponseModel::zeroed(&schema, 1, sim, 1)
        .map_err(|error| MatchError::Schema(error.to_string()))?;
    let mut settings = plan.default.clone();
    let family = schema
        .epochs
        .iter()
        .find(|epoch| epoch.id == 1)
        .and_then(|epoch| epoch.native_sim(sim))
        .map(|native| &native.look);
    let applies = |key: &looklab_schema::ControlKey| match family {
        Some(family) => plan
            .by_key
            .get(key)
            .is_some_and(|index| plan.controls[*index].scope.includes(family)),
        None => true,
    };

    for control in &mut crm.controls {
        if !applies(&control.key) || control.values.is_empty() {
            continue;
        }
        let pick = 1 + (rng.next_u32() as usize % control.values.len());
        let value_index = pick % control.values.len();
        let value = control.values[value_index].value.clone();
        let layers = control.layers();
        let mut delta = Delta::default();
        for layer in layers {
            let features = layer.feature_count();
            let entries = match layer {
                LayerKind::Tone | LayerKind::Tint => {
                    let count = 2 + (rng.next_u32() as usize % 3);
                    let mut chosen = Vec::with_capacity(count);
                    for _ in 0..count {
                        let feature = rng.next_u32() % features;
                        if !chosen.iter().any(|(entry, _)| *entry == feature) {
                            let value = match layer {
                                LayerKind::Tone => 0.35 * gaussian(&mut rng),
                                _ => 0.6 * gaussian(&mut rng),
                            };
                            chosen.push((feature, value));
                        }
                    }
                    chosen
                }
                _ => (0..features)
                    .map(|feature| (feature, 0.25 * gaussian(&mut rng)))
                    .collect(),
            };
            delta.layers.push(LayerDelta { layer, entries });
        }
        control.values[value_index].delta = delta;
        settings.set(control.key.clone(), value);
    }

    for control in &mut crm.wb.controls {
        if !applies(&control.key) {
            continue;
        }
        if control.values.is_empty() {
            continue;
        }
        let value_index = rng.next_u32() as usize % control.values.len();
        let value = control.values[value_index].value.clone();
        let magnitude = 0.006 + 0.006 * rng.next_u32() as f64 / u32::MAX as f64;
        let sign = if rng.next_u32() & 1 == 0 { 1.0 } else { -1.0 };
        control.values[value_index].log_gain = if control.key.as_str().ends_with("_r") {
            [sign * magnitude, 0.0]
        } else {
            [0.0, sign * magnitude]
        };
        settings.set(control.key.clone(), value);
    }

    for mode in &mut crm.exposure.modes {
        if mode.value
            == ControlValue::Enum(
                looklab_schema::EnumValue::new("dr200")
                    .map_err(|error| MatchError::Schema(error.to_string()))?,
            )
        {
            mode.ev = -0.25;
            settings.set(mode.control.clone(), mode.value.clone());
        }
    }
    let ec = plan
        .controls
        .iter()
        .position(|control| control.key.as_str() == "exposure_compensation");
    if let Some(index) = ec {
        let steps = plan.domains[index].values.len();
        let value_index = 1 + (rng.next_u32() as usize % (steps - 1));
        settings.set(
            plan.domains[index].key.clone(),
            plan.domains[index].values[value_index].clone(),
        );
    }

    crm.support = truth_support(&crm, &settings);
    crm.validate()
        .map_err(|error| MatchError::Schema(error.to_string()))?;
    let model = MatchModel::new(
        &schema,
        base_look,
        crm,
        transform(),
        None,
        1,
        1,
        OutputEncoding::Srgb,
    )?;
    Ok(SyntheticBody { model, settings })
}

/// Evidence at each control's default, at the truth's value and at every value with a response.
fn truth_support(crm: &ControlResponseModel, settings: &Settings) -> Support {
    let mut controls = Vec::new();
    let mut add = |key: &ControlKey, default: &ControlValue, responded: Vec<&ControlValue>| {
        let mut observed = vec![default.clone()];
        for value in settings.get(key).into_iter().chain(responded) {
            if !observed.contains(value) {
                observed.push(value.clone());
            }
        }
        controls.push(ControlSupport {
            key: key.clone(),
            default: default.clone(),
            observed,
            evidence: Vec::new(),
        });
    };
    for control in &crm.controls {
        let responded = control
            .values
            .iter()
            .filter(|response| !response.delta.is_empty())
            .map(|response| &response.value)
            .collect();
        add(&control.key, &control.default, responded);
    }
    for control in &crm.wb.controls {
        let responded = control
            .values
            .iter()
            .filter(|response| response.log_gain != [0.0, 0.0])
            .map(|response| &response.value)
            .collect();
        add(&control.key, &control.default, responded);
    }
    for step in &crm.exposure.steps {
        add(&step.key, &ControlValue::Step(step.default), Vec::new());
    }
    Support { controls }
}

pub fn degraded(seed: u64, factor: f64) -> Result<SyntheticBody> {
    Ok(body(seed)?.degraded(factor))
}

fn gaussian(rng: &mut ChaCha12Rng) -> f64 {
    let u1 = (rng.next_u32() as f64 + 0.5) / (u32::MAX as f64 + 1.0);
    let u2 = (rng.next_u32() as f64 + 0.5) / (u32::MAX as f64 + 1.0);
    (-2.0 * libm::log(u1)).sqrt() * libm::cos(2.0 * core::f64::consts::PI * u2)
}

/// Samples obey the fitting contract: `in_rgb = A_c⁻¹ · scene`, without the
/// realization's WB or exposure effects.
pub fn observed(
    model: &MatchModel,
    settings: &Settings,
    probes: &ProbeSet,
    sample_limit: usize,
) -> Result<SampleSet> {
    let mut in_rgb = Vec::new();
    let mut out_rgb = Vec::new();
    let stride = (probes.probes.len() / sample_limit.max(1)).max(1);
    let exposure = libm::pow(2.0, model.fixed_exposure_ev(settings));
    let realization = model.realize(settings)?;
    let metric = crate::metric::ScoringMetric::RenderedPostClipV1;
    for probe in probes.probes.iter().step_by(stride) {
        let scene = probe.xyz;
        let camera = model.camera_from_scene(scene).map(|value| value * exposure);
        if camera
            .iter()
            .any(|value| !value.is_finite() || *value < -0.4 || *value > 32.0)
        {
            continue;
        }
        let prediction = model.scored_ucs(metric, &realization, scene);
        let jmh = ucs_to_jmh(prediction, UcsSpace::Ucs);
        let xyz = reference_model().jmh_to_xyz(jmh);
        let linear = RgbSpace::Srgb.xyz_to_rgb_linear(xyz);
        if [linear.r, linear.g, linear.b]
            .iter()
            .any(|value| !(0.02..=0.98).contains(value))
        {
            continue;
        }
        in_rgb.push(camera.map(|value| value as f32));
        out_rgb.push([linear.r, linear.g, linear.b].map(|value| value as f32));
    }
    if in_rgb.is_empty() {
        return Err(MatchError::EmptyObserved);
    }
    let n = in_rgb.len();
    let header = SampleHeader {
        n: n as u32,
        input_space: InputSpace::CameraRgbWbLinear,
        output_space: OutputSpace::Srgb,
        wb_multipliers: [1.0, 1.0, 1.0],
        cct_hint_k: 0.0,
        exposure_hint_ev: 0.0,
        rerender_group: None,
        prep_version: PrepVersion::new(0),
        prior_transform_version: PriorTransformVersion::new(0),
        prep_params_hash: PrepParamsHash::new([0; 32]),
    };
    SampleSet::new(
        header,
        in_rgb,
        out_rgb,
        vec![1.0; n],
        vec![SampleFlags::NONE; n],
    )
    .map_err(MatchError::Samples)
}

pub fn true_look(seed: u64) -> Look {
    looklab_fit::synth::truth_look(seed)
}
