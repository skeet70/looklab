// SPDX-License-Identifier: AGPL-3.0-or-later
//! Section D pins: one published match bundle (`data/bundles/<make>/<model>/<epoch>/<id>/`),
//! its Provia realization, body calibration and gauge, evaluated with the renderer-study laws
//! of `looklab_model::experimental_render` on the realization's pre-clip Look.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use looklab_color::{Mat3, RgbSpace, Xyz};
use looklab_match::{MatchModel, Plan};
use looklab_model::LookDocument;
use looklab_model::experimental_render::ExperimentalLaw;
use looklab_model::realization::{Settings, decode_crm};
use looklab_schema::{
    ControlSchema, MatchParams, MatchRealizationParams, OutputEncoding, WbModeKey,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const SIM: &str = "provia";

pub struct Pins {
    schema: ControlSchema,
    model: MatchModel,
    params: MatchParams,
    settings: Settings,
    designated: Option<String>,
    reference_wb: Option<String>,
    realization_id: String,
    family: String,
    k: f64,
    bundle: PathBuf,
    hashes: BTreeMap<String, String>,
    foreign: Option<String>,
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Pins {
    pub fn load(dir: &Path) -> Result<Self> {
        let mut hashes = BTreeMap::new();
        let mut read = |name: &str| -> Result<Vec<u8>> {
            let bytes =
                std::fs::read(dir.join(name)).with_context(|| format!("pins: reading {name}"))?;
            hashes.insert(name.to_owned(), sha256(&bytes));
            Ok(bytes)
        };
        let manifest: Value = serde_json::from_slice(&read("manifest.json")?)?;
        let artifacts: Vec<Value> = serde_json::from_slice(&read("artifacts.json")?)?;
        let sim = manifest["sims"]
            .as_array()
            .and_then(|sims| sims.iter().find(|s| s["native_sim"] == SIM))
            .with_context(|| format!("pins: the bundle has no {SIM} realization"))?
            .clone();
        let name = |key: &str| -> Result<String> {
            sim[key]
                .as_str()
                .map(str::to_owned)
                .with_context(|| format!("pins: {SIM} entry lacks {key}"))
        };
        // A manifest entry names an artifact by SHA-256; artifacts.json maps it to the stored file name.
        let artifact = |key: &str| -> Result<String> {
            let digest = name(key)?;
            artifacts
                .iter()
                .find(|a| a["sha256"] == digest.as_str() || a["name"] == digest.as_str())
                .and_then(|a| a["name"].as_str())
                .map(str::to_owned)
                .with_context(|| format!("pins: artifacts.json lists no {key} {digest}"))
        };
        let schema_yaml = String::from_utf8(read("body.yaml")?)?;
        let schema = looklab_schema::validate_control_schema(&schema_yaml)
            .map_err(|errors| anyhow!("pins: body.yaml: {errors:?}"))?;
        let params: MatchParams = serde_json::from_slice(&read(&artifact("body_params")?)?)?;
        params
            .validate(&schema.body)
            .map_err(|e| anyhow!("pins: body params: {e}"))?;
        let realization: MatchRealizationParams =
            serde_json::from_slice(&read(&artifact("realization_params")?)?)?;
        realization
            .validate()
            .map_err(|e| anyhow!("pins: realization params: {e}"))?;
        let base = LookDocument::decode(&read(&artifact("base_artifact")?)?)
            .map_err(|e| anyhow!("pins: base Look: {e}"))?;
        let crm = decode_crm(&read(&artifact("control_response")?)?)
            .map_err(|e| anyhow!("pins: control response: {e}"))?;
        let gauge: Value = serde_json::from_slice(&read("gauge.json")?)?;
        for (file, digest) in &hashes {
            if let Some(entry) = artifacts.iter().find(|a| a["name"] == file.as_str()) {
                ensure!(
                    entry["sha256"] == digest.as_str(),
                    "pins: {file} does not match artifacts.json"
                );
            }
        }
        let epoch_id = manifest["epoch"]
            .as_u64()
            .or_else(|| manifest["epoch"].as_str().and_then(|s| s.parse().ok()))
            .context("pins: manifest epoch")?;
        let epoch_id = u32::try_from(epoch_id)?;
        let epoch = schema
            .epochs
            .iter()
            .find(|e| e.id == epoch_id)
            .context("pins: epoch missing from body.yaml")?;
        let settings = Plan::from_epoch(epoch)
            .map_err(|e| anyhow!("pins: control plan: {e}"))?
            .default;
        let k = realization.clip_k;
        let model = MatchModel::new(
            &schema,
            base.layers
                .clone()
                .context("pins: base Look has no layers")?,
            crm,
            Mat3(params.transform.camera_to_xyz),
            None,
            params.transform.version,
            realization.version,
            OutputEncoding::Srgb,
        )
        .map_err(|e| anyhow!("pins: match model: {e}"))?
        .with_params(params.clone())
        .map_err(|e| anyhow!("pins: body params: {e}"))?
        .with_realization(realization.clone());
        let reference_wb = gauge["wb_mode"]
            .as_u64()
            .and_then(|id| gauge["inventory"]["wb"][id.to_string()].as_str())
            .map(str::to_owned);
        Ok(Self {
            model,
            params,
            settings,
            designated: gauge["designated"].as_str().map(str::to_owned),
            reference_wb,
            realization_id: name("realization")?,
            family: format!(
                "{} v{}",
                sim["family_version"]["family"].as_str().unwrap_or(SIM),
                sim["family_version"]["version"]
            ),
            k,
            bundle: dir.to_path_buf(),
            hashes,
            schema,
            foreign: None,
        })
    }

    /// Refuses pins for another body unless this is a declared pipeline dry run.
    pub fn check_body(&mut self, camera_model: &str, dry_run: bool) -> Result<()> {
        let frames = format!("fujifilm/{}", camera_model.to_ascii_lowercase());
        if frames == self.schema.body.as_str() {
            return Ok(());
        }
        if !dry_run {
            bail!(
                "pins are for {}, the frames are from {frames}",
                self.schema.body.as_str()
            );
        }
        self.foreign = Some(format!(
            "pipeline dry run: {} pins applied to {frames} frames; the numbers test nothing",
            self.schema.body.as_str()
        ));
        Ok(())
    }

    pub fn camera_to_xyz(&self) -> Mat3 {
        Mat3(self.params.transform.camera_to_xyz)
    }

    pub fn k(&self) -> f64 {
        self.k
    }

    pub fn describe(&self) -> Value {
        json!({
            "available": true,
            "reason": self.foreign,
            "body": self.schema.body.as_str(),
            "realization": self.realization_id,
            "look": self.family,
            "k": self.k,
            "source": format!("published match bundle {} (control settings: schema defaults; firmware: the realization's single entry)", self.bundle.display()),
            "hashes": self.hashes,
        })
    }

    /// `camera` is white-balanced, white-normalised, gain-corrected linear camera RGB.
    pub fn predict(
        &self,
        camera: [f64; 3],
        wb_mode: Option<&str>,
        camera_model: &str,
        space: RgbSpace,
        observed: &[f64],
    ) -> Value {
        let key = wb_mode.map(|mode| {
            mode.split(|c: char| !c.is_ascii_alphanumeric())
                .collect::<String>()
        });
        let frame_body = format!("fujifilm/{}", camera_model.to_ascii_lowercase());
        let fitted = key.as_deref().is_some_and(|key| {
            self.params
                .wb
                .iter()
                .any(|offset| offset.mode.as_str() == key)
        });
        let reference = key.is_some()
            && key == self.reference_wb
            && self.designated.as_deref() == Some(frame_body.as_str());
        let chroma_available = fitted || reference;
        let wb_key = key.as_deref().and_then(|key| WbModeKey::new(key).ok());
        let model = self.model.clone().with_modes(wb_key, None);
        let realization = match model.realize_captured(&self.settings) {
            Ok(realization) => realization,
            Err(error) => {
                return json!({"available": false, "reason": format!("realization: {error}"), "chroma_available": false});
            }
        };
        let xyz: Xyz = model.xyz_from_camera(&realization, camera);
        let mut rendered = Vec::new();
        for law in [ExperimentalLaw::TanhSoftV1, ExperimentalLaw::LowerC2V2] {
            match law.render_look(&realization.look, xyz, space, realization.look.clip.k) {
                Ok(pixel) => rendered.push(pixel),
                Err(violation) => {
                    return json!({"available": false, "reason": format!("{law:?} domain violation: {violation:?}"), "chroma_available": false});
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
        let mut reasons = Vec::new();
        if let Some(foreign) = &self.foreign {
            reasons.push(foreign.clone());
        }
        if !chroma_available {
            reasons.push(format!(
                "no pinned body WB offset for class {} on {frame_body}; lightness only",
                key.as_deref().unwrap_or("unknown")
            ));
        }
        json!({
            "available": true,
            "reason": if reasons.is_empty() { Value::Null } else { json!(reasons.join("; ")) },
            "chroma_available": chroma_available,
            "wb_class": key,
            "exposure_ev": realization.exposure_ev,
            "wb_gain": realization.wb_gain,
            "v1": {"encoded": encoded(0), "code": rendered[0].code8},
            "v2": {"encoded": encoded(1), "code": rendered[1].code8},
            "error_v1": error(0),
            "error_v2": error(1),
        })
    }
}
