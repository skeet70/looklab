// SPDX-License-Identifier: AGPL-3.0-or-later
//! Section D pins, evaluated with the renderer-study laws of
//! `looklab_model::experimental_render` on the realization's pre-clip Look.
//!
//! Two sources: a published match bundle directory (`manifest.json`, `artifacts.json` and the
//! artifacts it lists), or an immutable realization revision exported with `revision.json`
//! naming its realization params, Look, body params and gauge by SHA-256. The composition is
//! `MatchModel::realize_captured` and `xyz_from_camera` (docs/02 §2): the realization's Look with
//! its firmware offset and clip width, the control response at schema-default settings when the
//! realization has one, and the body's exposure-mode and WB-class offsets.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail, ensure};
use looklab_color::{Mat3, RgbSpace, Xyz};
use looklab_match::Plan;
use looklab_model::experimental_render::ExperimentalLaw;
use looklab_model::realization::{
    ControlResponseModel, ExposureInput, Settings, decode_crm, realize,
};
use looklab_model::{Look, LookDocument};
use looklab_schema::{FirmwareRange, FirmwareVersion, MatchParams, MatchRealizationParams};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const SIM: &str = "provia";

pub struct Pins {
    base_look: Look,
    crm: Option<ControlResponseModel>,
    settings: Settings,
    params: MatchParams,
    realization: MatchRealizationParams,
    designated: Option<String>,
    reference_wb: Option<String>,
    realization_id: String,
    family: String,
    family_id: String,
    source: String,
    composition: &'static str,
    label: Option<String>,
    hashes: BTreeMap<String, String>,
    foreign: Option<String>,
    /// The pinned epoch's declared firmware range; `None` for a revision export, which carries no
    /// body schema, so only listed versions are scored.
    epoch_range: Option<FirmwareRange>,
    /// Documentation the owner accepted as rendering equivalence for unmeasured in-range versions.
    equivalence_basis: Option<String>,
}

/// Per-frame inputs that select offsets.
pub struct FrameContext<'a> {
    pub camera_model: &'a str,
    pub wb_mode: Option<&'a str>,
    pub dr_percent: Option<&'a str>,
    pub firmware: Option<&'a str>,
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

struct Reader<'a> {
    dir: &'a Path,
    hashes: BTreeMap<String, String>,
}

impl Reader<'_> {
    fn read(&mut self, name: &str) -> Result<Vec<u8>> {
        let bytes =
            std::fs::read(self.dir.join(name)).with_context(|| format!("pins: reading {name}"))?;
        self.hashes.insert(name.to_owned(), sha256(&bytes));
        Ok(bytes)
    }

    /// Reads an artifact stored under its own SHA-256 and checks the content against the name.
    fn read_addressed(&mut self, digest: &str) -> Result<Vec<u8>> {
        let bytes = self.read(digest)?;
        ensure!(
            sha256(&bytes) == digest,
            "pins: {digest} content does not match its name"
        );
        Ok(bytes)
    }
}

impl Pins {
    pub fn load(dir: &Path) -> Result<Self> {
        if dir.join("revision.json").is_file() {
            Self::load_revision(dir)
        } else {
            Self::load_bundle(dir)
        }
    }

    fn load_bundle(dir: &Path) -> Result<Self> {
        let mut reader = Reader {
            dir,
            hashes: BTreeMap::new(),
        };
        let manifest: Value = serde_json::from_slice(&reader.read("manifest.json")?)?;
        let artifacts: Vec<Value> = serde_json::from_slice(&reader.read("artifacts.json")?)?;
        let sim = manifest["sims"]
            .as_array()
            .and_then(|sims| sims.iter().find(|s| s["native_sim"] == SIM))
            .with_context(|| format!("pins: the bundle has no {SIM} realization"))?
            .clone();
        let field = |key: &str| -> Result<String> {
            sim[key]
                .as_str()
                .map(str::to_owned)
                .with_context(|| format!("pins: {SIM} entry lacks {key}"))
        };
        // A manifest entry names an artifact by SHA-256; artifacts.json maps it to the stored file name.
        let file = |key: &str| -> Result<String> {
            let digest = field(key)?;
            artifacts
                .iter()
                .find(|a| a["sha256"] == digest.as_str() || a["name"] == digest.as_str())
                .and_then(|a| a["name"].as_str())
                .map(str::to_owned)
                .with_context(|| format!("pins: artifacts.json lists no {key} {digest}"))
        };
        let schema_yaml = String::from_utf8(reader.read("body.yaml")?)?;
        let schema = looklab_schema::validate_control_schema(&schema_yaml)
            .map_err(|errors| anyhow!("pins: body.yaml: {errors:?}"))?;
        let params: MatchParams = serde_json::from_slice(&reader.read(&file("body_params")?)?)?;
        params
            .validate(&schema.body)
            .map_err(|e| anyhow!("pins: body params: {e}"))?;
        let realization: MatchRealizationParams =
            serde_json::from_slice(&reader.read(&file("realization_params")?)?)?;
        realization
            .validate()
            .map_err(|e| anyhow!("pins: realization params: {e}"))?;
        let base = LookDocument::decode(&reader.read(&file("base_artifact")?)?)
            .map_err(|e| anyhow!("pins: base Look: {e}"))?;
        let crm = decode_crm(&reader.read(&file("control_response")?)?)
            .map_err(|e| anyhow!("pins: control response: {e}"))?;
        let gauge: Value = serde_json::from_slice(&reader.read("gauge.json")?)?;
        for (name, digest) in &reader.hashes {
            if let Some(entry) = artifacts.iter().find(|a| a["name"] == name.as_str()) {
                ensure!(
                    entry["sha256"] == digest.as_str(),
                    "pins: {name} does not match artifacts.json"
                );
            }
        }
        let epoch_id = manifest["epoch"]
            .as_u64()
            .or_else(|| manifest["epoch"].as_str().and_then(|s| s.parse().ok()))
            .context("pins: manifest epoch")?;
        let epoch = schema
            .epochs
            .iter()
            .find(|e| u64::from(e.id) == epoch_id)
            .context("pins: epoch missing from body.yaml")?;
        let settings = Plan::from_epoch(epoch)
            .map_err(|e| anyhow!("pins: control plan: {e}"))?
            .default;
        Ok(Self {
            base_look: base.layers.context("pins: base Look has no layers")?,
            crm: Some(crm),
            settings,
            params,
            realization,
            designated: gauge["designated"].as_str().map(str::to_owned),
            reference_wb: reference_wb(&gauge),
            realization_id: field("realization")?,
            family_id: sim["family_version"]["family"]
                .as_str()
                .unwrap_or(SIM)
                .to_owned(),
            family: format!(
                "{} v{}",
                sim["family_version"]["family"].as_str().unwrap_or(SIM),
                sim["family_version"]["version"]
            ),
            composition: "control response at schema-default settings, exact-firmware offset (reference composition for an unmeasured in-range version), body exposure-mode and WB-class offsets",
            source: format!(
                "published match bundle {} (control settings: schema defaults)",
                dir.display()
            ),
            label: None,
            hashes: reader.hashes,
            foreign: None,
            epoch_range: Some(epoch.firmware.clone()),
            equivalence_basis: None,
        })
    }

    fn load_revision(dir: &Path) -> Result<Self> {
        let mut reader = Reader {
            dir,
            hashes: BTreeMap::new(),
        };
        let revision: Value = serde_json::from_slice(&reader.read("revision.json")?)?;
        let digest = |key: &str| -> Result<String> {
            revision["artifacts"][key]
                .as_str()
                .map(str::to_owned)
                .with_context(|| format!("pins: revision.json lacks artifacts.{key}"))
        };
        let params: MatchParams =
            serde_json::from_slice(&reader.read_addressed(&digest("body_params")?)?)?;
        params
            .validate(&params.body)
            .map_err(|e| anyhow!("pins: body params: {e}"))?;
        let realization: MatchRealizationParams =
            serde_json::from_slice(&reader.read_addressed(&digest("realization_params")?)?)?;
        realization
            .validate_native()
            .map_err(|e| anyhow!("pins: realization params: {e}"))?;
        let base = LookDocument::decode(&reader.read_addressed(&digest("look")?)?)
            .map_err(|e| anyhow!("pins: Look: {e}"))?;
        let gauge: Value = serde_json::from_slice(&reader.read_addressed(&digest("gauge")?)?)?;
        let id = revision["revision"].as_str().context("pins: revision id")?;
        ensure!(
            realization.control_response_version == 0,
            "pins: revision {id} names control response version {}, which this export does not carry",
            realization.control_response_version
        );
        Ok(Self {
            base_look: base.layers.context("pins: Look has no layers")?,
            crm: None,
            settings: Settings::new(),
            params,
            realization,
            designated: gauge["designated"].as_str().map(str::to_owned),
            reference_wb: reference_wb(&gauge),
            realization_id: id.to_owned(),
            family_id: revision["family"].as_str().unwrap_or(SIM).to_owned(),
            family: format!(
                "{} v{}",
                revision["family"].as_str().unwrap_or(SIM),
                revision["family_version"]
            ),
            composition: "no control response, exact-firmware offset, body exposure-mode and WB-class offsets",
            source: format!(
                "{} ({})",
                dir.display(),
                revision["selection"]
                    .as_str()
                    .unwrap_or("selection not recorded")
            ),
            label: Some("immutable revision, no published bundle".to_owned()),
            hashes: reader.hashes,
            foreign: None,
            epoch_range: None,
            equivalence_basis: None,
        })
    }

    /// Refuses pins for another body unless this is a declared pipeline dry run.
    pub fn check_body(&mut self, camera_model: &str, dry_run: bool) -> Result<()> {
        let frames = body_of(camera_model);
        if frames == self.params.body.as_str() {
            return Ok(());
        }
        if !dry_run {
            bail!(
                "pins are for {}, the frames are from {frames}",
                self.params.body.as_str()
            );
        }
        self.foreign = Some(format!(
            "pipeline dry run: {} pins applied to {frames} frames; the numbers test nothing",
            self.params.body.as_str()
        ));
        Ok(())
    }

    /// Labels unmeasured in-range versions as treated rendering-equivalent on a documented basis,
    /// which is still not a measured contrast.
    pub fn set_equivalence_basis(&mut self, basis: String) {
        self.equivalence_basis = Some(basis);
    }

    /// The documented equivalence basis, when unmeasured in-range firmware is treated as equivalent.
    pub fn equivalence_basis(&self) -> Option<&str> {
        self.equivalence_basis.as_deref()
    }

    fn listed(&self, version: &FirmwareVersion) -> bool {
        self.realization
            .firmware
            .iter()
            .any(|entry| &entry.firmware.version == version)
    }

    fn in_range(&self, version: &FirmwareVersion) -> bool {
        self.epoch_range
            .as_ref()
            .is_some_and(|range| range.from <= *version && *version <= range.to)
    }

    /// The version whose composition is the offset-zero reference: the binding's reference when
    /// the table is bound, else the listed entries with zero offsets.
    fn reference(&self) -> String {
        if let Some(reference) = self
            .realization
            .firmware_binding
            .as_ref()
            .and_then(|binding| binding.reference.as_ref())
        {
            return reference.version.to_string();
        }
        self.realization
            .firmware
            .iter()
            .filter(|entry| entry.t_shift == 0.0 && entry.log_g_shift == 0.0)
            .map(|entry| entry.firmware.version.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The label every prediction carries when `firmware` is an unmeasured version inside the
    /// pinned epoch's declared range.
    pub fn firmware_note(&self, firmware: Option<&str>) -> Option<String> {
        let version = firmware?.parse::<FirmwareVersion>().ok()?;
        if self.listed(&version) || !self.in_range(&version) {
            return None;
        }
        let reference = self.reference();
        Some(match &self.equivalence_basis {
            Some(basis) => format!(
                "firmware {version}; realization fitted on {reference}; treated as rendering-equivalent per {basis}; not a measured contrast"
            ),
            None => {
                let range = self.epoch_range.as_ref().expect("in range");
                format!(
                    "measured on firmware {reference}; firmware {version} has not been measured (epoch range {}–{}); reference composition; any firmware effect is unseparated",
                    range.from, range.to
                )
            }
        })
    }

    pub fn camera_to_xyz(&self) -> Mat3 {
        Mat3(self.params.transform.camera_to_xyz)
    }

    pub fn k(&self) -> f64 {
        self.realization.clip_k
    }

    /// The realization's film-simulation family id, such as `classic-chrome`.
    pub fn family_id(&self) -> &str {
        &self.family_id
    }

    /// The body's fitted WB-class offsets, natural-log gains on r and b.
    pub fn wb_offsets(&self) -> Value {
        json!(
            self.params
                .wb
                .iter()
                .map(|offset| json!({"mode": offset.mode.as_str(), "r": offset.r, "b": offset.b}))
                .collect::<Vec<_>>()
        )
    }

    pub fn describe(&self) -> Value {
        let reason: Vec<&str> = self
            .label
            .iter()
            .chain(self.foreign.iter())
            .map(String::as_str)
            .collect();
        json!({
            "available": true,
            "reason": if reason.is_empty() { Value::Null } else { json!(reason.join("; ")) },
            "body": self.params.body.as_str(),
            "realization": self.realization_id,
            "look": self.family,
            "k": self.k(),
            "source": self.source,
            "composition": self.composition,
            "hashes": self.hashes,
        })
    }

    /// The realized Look and scene XYZ for one patch; `camera` is white-balanced,
    /// white-normalised, gain-corrected linear camera RGB.
    pub fn compose(
        &self,
        camera: [f64; 3],
        frame: &FrameContext<'_>,
    ) -> std::result::Result<Composed, String> {
        let frame_body = body_of(frame.camera_model);
        let Some(version) = frame
            .firmware
            .and_then(|v| v.parse::<FirmwareVersion>().ok())
        else {
            return Err("frame firmware version not recorded".to_owned());
        };
        // A listed version takes its own offset; an unmeasured version inside the epoch's declared
        // range takes the reference composition (offset zero) and a label; anything else is refused.
        let shift = match self
            .realization
            .firmware
            .iter()
            .find(|entry| entry.firmware.version == version)
        {
            Some(entry) => [entry.t_shift, entry.log_g_shift],
            None if self.in_range(&version) => [0.0, 0.0],
            None => {
                let listed: Vec<String> = self
                    .realization
                    .firmware
                    .iter()
                    .map(|entry| entry.firmware.version.to_string())
                    .collect();
                return Err(format!(
                    "no firmware offset for {version} in the realization (listed: {}) and {}",
                    listed.join(", "),
                    match &self.epoch_range {
                        Some(range) =>
                            format!("outside the epoch range {}–{}", range.from, range.to),
                        None => "no declared epoch range in the pins".to_owned(),
                    }
                ));
            }
        };
        let mut look = looklab_fit::firmware_look(&self.base_look, shift);
        look.clip.k = self.realization.clip_k;
        let mut realization = realize(
            &look,
            self.crm.as_ref(),
            &self.settings,
            ExposureInput::CapturedRaw,
        )
        .map_err(|error| format!("realization: {error}"))?;
        let key = frame.wb_mode.map(|mode| {
            mode.split(|c: char| !c.is_ascii_alphanumeric())
                .collect::<String>()
        });
        let fitted = self
            .params
            .wb
            .iter()
            .find(|offset| key.as_deref() == Some(offset.mode.as_str()));
        let reference = key.is_some()
            && key == self.reference_wb
            && self.designated.as_deref() == Some(frame_body.as_str());
        if let Some(offset) = fitted {
            realization.wb_gain[0] *= libm::exp(offset.r);
            realization.wb_gain[2] *= libm::exp(offset.b);
        }
        let dr_mode = frame.dr_percent.map(|percent| format!("dr{percent}"));
        let exposure_offset: f64 = self
            .params
            .exposure
            .iter()
            .filter(|entry| dr_mode.as_deref() == Some(entry.mode.as_str()))
            .map(|entry| entry.offset)
            .sum();
        realization.exposure_ev += exposure_offset;
        let gain = libm::exp2(realization.exposure_ev);
        let xyz = Xyz::from_array(self.camera_to_xyz().mul_vec([
            camera[0] * realization.wb_gain[0] * gain,
            camera[1] * realization.wb_gain[1] * gain,
            camera[2] * realization.wb_gain[2] * gain,
        ]));
        Ok(Composed {
            look: realization.look,
            xyz,
            exposure_ev: realization.exposure_ev,
            wb_gain: realization.wb_gain,
            chroma_available: fitted.is_some() || reference,
            wb_class: key,
            firmware: version.to_string(),
            firmware_note: self.firmware_note(frame.firmware),
            frame_body,
        })
    }

    /// `camera` is white-balanced, white-normalised, gain-corrected linear camera RGB.
    pub fn predict(
        &self,
        camera: [f64; 3],
        frame: &FrameContext<'_>,
        space: RgbSpace,
        observed: &[f64],
    ) -> Value {
        let unavailable = |reason: String| json!({"available": false, "reason": reason, "chroma_available": false});
        let composed = match self.compose(camera, frame) {
            Ok(composed) => composed,
            Err(reason) => return unavailable(reason),
        };
        let Composed {
            look,
            xyz,
            chroma_available,
            ..
        } = &composed;
        let (look, xyz, chroma_available) = (look, *xyz, *chroma_available);
        let mut rendered = Vec::new();
        for law in [ExperimentalLaw::TanhSoftV1, ExperimentalLaw::LowerC2V2] {
            match law.render_look(look, xyz, space, look.clip.k) {
                Ok(pixel) => rendered.push(pixel),
                Err(violation) => {
                    return unavailable(format!("{law:?} domain violation: {violation:?}"));
                }
            }
        }
        let encoded = |i: usize| rendered[i].encoded.map(|v| 255.0 * v);
        let error = |i: usize| -> Value {
            if observed.len() == 3 {
                json!(
                    encoded(i)
                        .iter()
                        .zip(observed)
                        .map(|(p, o)| p - o)
                        .collect::<Vec<_>>()
                )
            } else {
                Value::Null
            }
        };
        let mut reasons: Vec<String> = self
            .label
            .iter()
            .chain(self.foreign.iter())
            .cloned()
            .collect();
        if !chroma_available {
            reasons.push(format!(
                "no pinned body WB offset for class {} on {}; lightness only",
                composed.wb_class.as_deref().unwrap_or("unknown"),
                composed.frame_body
            ));
        }
        reasons.extend(composed.firmware_note.iter().cloned());
        json!({
            "available": true,
            "reason": if reasons.is_empty() { Value::Null } else { json!(reasons.join("; ")) },
            "chroma_available": chroma_available,
            "wb_class": composed.wb_class,
            "firmware_note": composed.firmware_note,
            "firmware": composed.firmware,
            "exposure_ev": composed.exposure_ev,
            "wb_gain": composed.wb_gain,
            "v1": {"encoded": encoded(0), "code": rendered[0].code8},
            "v2": {"encoded": encoded(1), "code": rendered[1].code8},
            "error_v1": error(0),
            "error_v2": error(1),
        })
    }
}

pub struct Composed {
    pub look: Look,
    pub xyz: Xyz,
    pub exposure_ev: f64,
    pub wb_gain: [f64; 3],
    pub chroma_available: bool,
    pub wb_class: Option<String>,
    pub firmware: String,
    pub frame_body: String,
    /// Set when the frame's firmware is unlisted and described against a listed entry.
    pub firmware_note: Option<String>,
}

fn reference_wb(gauge: &Value) -> Option<String> {
    gauge["wb_mode"]
        .as_u64()
        .and_then(|id| gauge["inventory"]["wb"][id.to_string()].as_str())
        .map(str::to_owned)
}

fn body_of(camera_model: &str) -> String {
    format!("fujifilm/{}", camera_model.to_ascii_lowercase())
}
