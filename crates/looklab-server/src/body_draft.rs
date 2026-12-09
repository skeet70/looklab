// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::BTreeMap;

use looklab_meta::{
    ColorSaturation, DynamicRangeSetting, EffectStrength, FilmMode, FujiTag, GrainRoughness,
    GrainSize, MonochromeFilter, NoiseReduction, Sharpness, decode_dynamic_range_setting,
    decode_effect_strength, decode_film_mode, decode_grain_roughness, decode_grain_size,
    decode_noise_reduction, decode_sharpness,
};
use looklab_schema::{
    Availability, Body, BodyId, BodyKind, BodyStatus, Capabilities, CapabilityDomain,
    CapabilityKey, DocumentedCapability, FirmwareVersion, ManualCamera, MappingStatus, NativeSim,
    Rational, Sha256Hex, SourceKind, validate_body, validate_control_schema,
};
use serde::Serialize;

#[derive(Debug)]
pub struct BodyDraft {
    pub body: String,
    pub schema: String,
    pub transform: Option<String>,
    pub missing: Vec<String>,
    pub manual_digest: Option<Sha256Hex>,
}

#[derive(Debug, thiserror::Error)]
pub enum DraftError {
    #[error("{0}: no Fujifilm makernote decoder")]
    Decoder(BodyId),
    #[error("{0}: manual does not specify {1}")]
    Missing(BodyId, &'static str),
    #[error("invalid generated document: {0}")]
    Document(String),
    #[error(transparent)]
    Yaml(#[from] serde_norway::Error),
}

#[derive(Serialize)]
struct Schema<'a> {
    body: &'a BodyId,
    epochs: Vec<Epoch>,
}

#[derive(Serialize)]
struct Epoch {
    id: u32,
    firmware: Firmware,
    native_sims: Vec<NativeSim>,
    #[serde(skip_serializing_if = "Option::is_none")]
    monochrome: Option<Monochrome>,
    exposure_modes: Vec<Key>,
    controls: Vec<Control>,
    solve_plan: Vec<Solve>,
}

#[derive(Serialize)]
struct Firmware {
    from: FirmwareVersion,
    to: FirmwareVersion,
}

#[derive(Serialize)]
struct Monochrome {
    families: Vec<looklab_schema::LookId>,
    filter: Vec<looklab_schema::LookId>,
    toning: Vec<looklab_schema::LookId>,
    grain_size: bool,
}

#[derive(Serialize)]
struct Key {
    key: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Tone,
    Color,
}

#[derive(Serialize)]
struct Solve {
    stage: Stage,
    controls: Vec<&'static str>,
}

#[derive(Serialize)]
struct Control {
    key: &'static str,
    #[serde(flatten)]
    domain: Domain,
    look_affecting: bool,
    #[serde(skip_serializing_if = "<[Affect]>::is_empty")]
    affects: &'static [Affect],
    #[serde(skip_serializing_if = "Option::is_none")]
    applies_to: Option<Vec<looklab_schema::LookId>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    constraints: Option<IsoConstraints>,
    #[serde(skip_serializing_if = "Option::is_none", flatten)]
    spatial: Option<Spatial>,
    makernote: Mapping,
    #[serde(skip)]
    stage: Option<Stage>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Affect {
    Tone,
    Exposure,
    Chroma,
    Lightness,
    Tint,
    Wb,
}

#[derive(Serialize)]
struct IsoConstraints {
    min_iso: BTreeMap<&'static str, u32>,
}

#[derive(Serialize)]
struct Spatial {
    spatial: bool,
    tolerated: Tolerance,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Tolerance {
    Any(&'static str),
    Neutral([Scalar; 1]),
}

#[derive(Serialize)]
#[serde(untagged)]
enum Scalar {
    Int(i64),
    Enum(&'static str),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Domain {
    Int {
        range: [i64; 2],
        step: i64,
        default: i64,
    },
    Decimal {
        range: [String; 2],
        step: String,
        default: i64,
    },
    Enum {
        values: Vec<&'static str>,
        default: &'static str,
    },
}

#[derive(Serialize)]
struct Mapping {
    tag: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    component: Option<u8>,
    #[serde(flatten)]
    encoding: Encoding,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback: Option<Box<Mapping>>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Encoding {
    #[serde(rename = "encoding")]
    Linear {
        scale: i64,
    },
    Values(BTreeMap<String, Vec<i64>>),
}

impl Mapping {
    fn new(tag: FujiTag, encoding: Encoding) -> Self {
        Self {
            tag: tag.exiftool_name(),
            component: None,
            encoding,
            fallback: None,
        }
    }

    fn scaled(tag: FujiTag, scale: i64) -> Self {
        Self::new(tag, Encoding::Linear { scale })
    }

    fn table(tag: FujiTag, raw: impl IntoIterator<Item = (impl ToString, i64)>) -> Self {
        let mut values: BTreeMap<String, Vec<i64>> = BTreeMap::new();
        for (setting, value) in raw {
            values.entry(setting.to_string()).or_default().push(value);
        }
        Self::new(tag, Encoding::Values(values))
    }
}

struct Derivation<'a> {
    camera: &'a ManualCamera,
    missing: Vec<String>,
}

impl<'a> Derivation<'a> {
    fn available(&self, key: CapabilityKey) -> Option<&'a DocumentedCapability> {
        self.camera
            .capabilities
            .iter()
            .find(|cap| cap.key == key && cap.availability == Availability::Available)
    }

    fn required(&self, key: CapabilityKey) -> DraftError {
        DraftError::Missing(self.camera.id.clone(), key.as_str())
    }

    fn capture(&self, key: CapabilityKey) -> bool {
        self.available(key).is_some()
    }

    fn enums(&self, key: CapabilityKey) -> Option<(&'a [String], Option<&'a str>)> {
        match &self.available(key)?.domain {
            CapabilityDomain::Enum { values, default } => Some((values, default.as_deref())),
            _ => None,
        }
    }

    fn numeric(&mut self, key: CapabilityKey) -> Option<Domain> {
        match &self.available(key)?.domain {
            CapabilityDomain::Integer {
                min,
                max,
                step: Some(step),
                default,
                ..
            } => Some(Domain::Int {
                range: [*min, *max],
                step: *step,
                default: default.unwrap_or(0),
            }),
            CapabilityDomain::Rational {
                min,
                max,
                step: Some(step),
                default,
                ..
            } => {
                let default = default
                    .as_ref()
                    .map(|value| Rational::parse(value).ok())
                    .unwrap_or(Some(Rational::from_integer(0)))?;
                if default.den != 1 {
                    return None;
                }
                Some(Domain::Decimal {
                    range: [min.clone(), max.clone()],
                    step: step.clone(),
                    default: default.num,
                })
            }
            _ => {
                self.missing
                    .push(format!("{key}: uniform documented range and step"));
                None
            }
        }
    }

    fn axis(&mut self, key: CapabilityKey, label: &'static str) -> Option<Domain> {
        let axis = match &self.available(key)?.domain {
            CapabilityDomain::Axes { axes } => axes.iter().find(|axis| axis.label == label),
            _ => None,
        };
        if let Some(axis) = axis
            && let (Some(min), Some(max), Some(step)) = (axis.min, axis.max, axis.step)
        {
            return Some(Domain::Int {
                range: [min, max],
                step,
                default: 0,
            });
        }
        self.missing
            .push(format!("{key}: documented {label} axis range and step"));
        None
    }

    fn firmware(&mut self) -> Result<Firmware, DraftError> {
        let mut from = None;
        let mut to = None;
        for source in &self.camera.sources {
            let scope = source.firmware_scope.as_str();
            let scope = scope.strip_prefix("latest listed Ver.").unwrap_or(scope);
            let (first, last) = scope.split_once('-').unwrap_or((scope, scope));
            if source.kind == SourceKind::OwnerManual {
                from = first.parse::<FirmwareVersion>().ok().or(from);
            }
            if let Ok(last) = last.parse::<FirmwareVersion>() {
                to = to.into_iter().chain([last]).max();
            }
        }
        let to = to.ok_or_else(|| {
            DraftError::Missing(self.camera.id.clone(), "firmware upper endpoint")
        })?;
        let from = from.unwrap_or_else(|| {
            self.missing
                .push("owner manual firmware lower endpoint (epoch has no lower bound)".to_owned());
            "0".parse().expect("firmware floor")
        });
        Ok(Firmware { from, to })
    }

    fn native(&mut self) -> Result<Vec<NativeSim>, DraftError> {
        let (values, _) = self
            .enums(CapabilityKey::NativeSimulations)
            .ok_or_else(|| self.required(CapabilityKey::NativeSimulations))?;
        let mut native = Vec::with_capacity(values.len());
        let mut missing = Vec::new();
        for label in values {
            if let Some(sim) = native_sim(label) {
                native.push(sim);
            } else {
                missing.push(format!("{label}: Fujifilm native simulation mapping"));
            }
        }
        self.missing.extend(missing);
        if native.is_empty() {
            return Err(self.required(CapabilityKey::NativeSimulations));
        }
        Ok(native)
    }

    fn dynamic_range(&mut self) -> Result<(Vec<Key>, Control), DraftError> {
        let cap = self
            .available(CapabilityKey::DynamicRange)
            .ok_or_else(|| self.required(CapabilityKey::DynamicRange))?;
        let (menu, _) = self
            .enums(CapabilityKey::DynamicRange)
            .ok_or_else(|| self.required(CapabilityKey::DynamicRange))?;
        let mut modes = Vec::new();
        let mut thresholds = BTreeMap::new();
        let mut ratios = Vec::new();
        let mut fallback = Vec::new();
        for (display, key, ratio, setting) in [
            ("100%", "dr100", 100, DynamicRangeSetting::Standard100),
            ("200%", "dr200", 200, DynamicRangeSetting::Wide1_230),
            ("400%", "dr400", 400, DynamicRangeSetting::Wide2_400),
        ] {
            if !menu.iter().any(|value| value == display) {
                continue;
            }
            let raw = (0..=0x201)
                .find(|&raw| decode_dynamic_range_setting(raw) == Some(setting))
                .expect("Fujifilm DR tag");
            if ratio != 100 {
                let prefix = format!("{display} requires ISO ");
                let threshold = cap
                    .notes
                    .as_deref()
                    .and_then(|notes| notes.split_once(&prefix))
                    .and_then(|(_, rest)| rest.split(|c: char| !c.is_ascii_digit()).next())
                    .and_then(|iso| iso.parse().ok());
                if let Some(threshold) = threshold {
                    thresholds.insert(key, threshold);
                } else {
                    self.missing.push(format!("{display}: manual minimum ISO"));
                    continue;
                }
            }
            modes.push(Key { key });
            ratios.push((key, ratio));
            fallback.push((key, i64::from(raw)));
        }
        if modes.first().is_none_or(|mode| mode.key != "dr100") {
            return Err(self.required(CapabilityKey::DynamicRange));
        }
        let mut mapping = Mapping::table(FujiTag::DevelopmentDynamicRange, ratios);
        mapping.fallback = Some(Box::new(Mapping::table(
            FujiTag::DynamicRangeSetting,
            fallback,
        )));
        let mut control = Control::new(
            "dynamic_range",
            Domain::Enum {
                values: modes.iter().map(|mode| mode.key).collect(),
                default: "dr100",
            },
            mapping,
        );
        control.affects = &[Affect::Tone, Affect::Exposure];
        control.look_affecting = true;
        control.stage = Some(Stage::Tone);
        control.constraints = Some(IsoConstraints {
            min_iso: thresholds,
        });
        Ok((modes, control))
    }
}

impl Control {
    fn new(key: &'static str, domain: Domain, makernote: Mapping) -> Self {
        Self {
            key,
            domain,
            look_affecting: false,
            affects: &[],
            applies_to: None,
            constraints: None,
            spatial: None,
            makernote,
            stage: None,
        }
    }

    fn render(mut self, affects: &'static [Affect], stage: Option<Stage>) -> Self {
        self.look_affecting = true;
        self.affects = affects;
        self.stage = stage;
        self
    }

    fn scope(mut self, families: &[looklab_schema::LookId]) -> Self {
        self.applies_to = Some(families.to_vec());
        self
    }

    fn spatial(mut self, tolerated: Tolerance) -> Self {
        self.spatial = Some(Spatial {
            spatial: true,
            tolerated,
        });
        self
    }
}

fn native_sim(label: &str) -> Option<NativeSim> {
    let (key, look, raw, monochrome) = match label {
        "PROVIA/STANDARD" => ("provia", "provia", FilmMode::Provia, false),
        "Velvia/VIVID" => ("velvia", "velvia", FilmMode::Velvia, false),
        "ASTIA/SOFT" => ("astia", "astia", FilmMode::Astia, false),
        "CLASSIC CHROME" => (
            "classic_chrome",
            "classic-chrome",
            FilmMode::ClassicChrome,
            false,
        ),
        "REALA ACE" => ("reala_ace", "reala-ace", FilmMode::RealaAce, false),
        "PRO Neg. Hi" => ("pro_neg_hi", "pro-neg-hi", FilmMode::ProNegHi, false),
        "PRO Neg. Std" => ("pro_neg_std", "pro-neg-std", FilmMode::ProNegStd, false),
        "CLASSIC Neg." => (
            "classic_negative",
            "classic-negative",
            FilmMode::ClassicNegative,
            false,
        ),
        "NOSTALGIC Neg." => (
            "nostalgic_neg",
            "nostalgic-neg",
            FilmMode::NostalgicNeg,
            false,
        ),
        "ETERNA/CINEMA" => ("eterna", "eterna", FilmMode::Eterna, false),
        "ETERNA BLEACH BYPASS" => (
            "eterna_bleach_bypass",
            "eterna-bleach-bypass",
            FilmMode::BleachBypass,
            false,
        ),
        _ => return mono_sim(label),
    };
    let value = (0..=0xB00).find(|&code| decode_film_mode(code) == Some(raw))?;
    Some(sim(key, look, FujiTag::FilmMode, value, monochrome))
}

fn sim(key: &str, look: &str, tag: FujiTag, value: u16, monochrome: bool) -> NativeSim {
    NativeSim {
        key: looklab_schema::SimKey::try_from(key.to_owned()).expect("simulation key"),
        look: looklab_schema::LookId::new(look).expect("family id"),
        makernote: looklab_schema::Makernote {
            tag: looklab_schema::MakernoteTag::try_from(tag.exiftool_name().to_owned())
                .expect("tag name"),
            value: looklab_schema::MakernoteValue(u64::from(value)),
        },
        monochrome,
    }
}

fn mono_sim(label: &str) -> Option<NativeSim> {
    use MonochromeFilter::{Green, NoFilter, Red, Sepia, Yellow};
    let (key, look, value) = match label {
        "ACROS" => ("acros", "acros", ColorSaturation::Acros(NoFilter)),
        "ACROS+Ye FILTER" => ("acros_ye", "acros", ColorSaturation::Acros(Yellow)),
        "ACROS+R FILTER" => ("acros_r", "acros", ColorSaturation::Acros(Red)),
        "ACROS+G FILTER" => ("acros_g", "acros", ColorSaturation::Acros(Green)),
        "MONOCHROME" => (
            "monochrome",
            "monochrome",
            ColorSaturation::Monochrome(NoFilter),
        ),
        "MONOCHROME+Ye FILTER" => (
            "monochrome_ye",
            "monochrome",
            ColorSaturation::Monochrome(Yellow),
        ),
        "MONOCHROME+R FILTER" => (
            "monochrome_r",
            "monochrome",
            ColorSaturation::Monochrome(Red),
        ),
        "MONOCHROME+G FILTER" => (
            "monochrome_g",
            "monochrome",
            ColorSaturation::Monochrome(Green),
        ),
        "SEPIA" => ("sepia", "sepia", ColorSaturation::Monochrome(Sepia)),
        _ => return None,
    };
    let raw = (0..=0x503).find(|&raw| ColorSaturation::from_raw(raw) == Some(value))?;
    Some(sim(key, look, FujiTag::Saturation, raw, true))
}

fn table<T>(
    max: u16,
    decode: impl Fn(u16) -> Option<T>,
    name: impl Fn(T) -> Option<&'static str>,
) -> impl Iterator<Item = (&'static str, i64)> {
    (0..=max).filter_map(move |raw| Some((name(decode(raw)?)?, i64::from(raw))))
}

fn strength(raw: u16) -> Option<EffectStrength> {
    decode_effect_strength(i32::from(raw))
}

fn strength_name(value: EffectStrength) -> Option<&'static str> {
    Some(match value {
        EffectStrength::Off => "off",
        EffectStrength::Weak => "weak",
        EffectStrength::Strong => "strong",
    })
}

fn menu_value(value: &str) -> Option<&'static str> {
    Some(match value {
        "OFF" => "off",
        "WEAK" => "weak",
        "STRONG" => "strong",
        "SMALL" => "small",
        "LARGE" => "large",
        _ => return None,
    })
}

fn menu_domain(menu: &[String], default: Option<&str>, inactive_off: bool) -> Domain {
    let mut values: Vec<_> = menu.iter().filter_map(|value| menu_value(value)).collect();
    if inactive_off && !values.contains(&"off") {
        values.insert(0, "off");
    }
    Domain::Enum {
        values,
        default: default.and_then(menu_value).unwrap_or("off"),
    }
}

fn families(sims: &[NativeSim], monochrome: bool) -> Vec<looklab_schema::LookId> {
    let mut families = Vec::new();
    for sim in sims.iter().filter(|sim| sim.monochrome == monochrome) {
        if !families.contains(&sim.look) {
            families.push(sim.look.clone());
        }
    }
    families
}

/// Undocumented factory settings use neutral baselines.
pub fn derive(camera: &ManualCamera) -> Result<BodyDraft, DraftError> {
    use CapabilityKey as Cap;
    if !looklab_meta::make_has_look_fields(Some(&camera.make)) {
        return Err(DraftError::Decoder(camera.id.clone()));
    }
    let mut draft = Derivation {
        camera,
        missing: Vec::new(),
    };
    let (spaces, _) = draft
        .enums(Cap::JpegColorSpaces)
        .ok_or_else(|| draft.required(Cap::JpegColorSpaces))?;
    let jpeg_color_spaces = spaces
        .iter()
        .map(|space| {
            space
                .replace(' ', "")
                .try_into()
                .map_err(|error: looklab_schema::IdError| DraftError::Document(error.to_string()))
        })
        .collect::<Result<_, _>>()?;
    let body = serde_norway::to_string(&Body {
        id: camera.id.clone(),
        make: camera.make.clone(),
        model: camera.model.clone(),
        exif_aliases: Vec::new(),
        kind: BodyKind::Camera,
        status: BodyStatus::Active,
        mapping_status: MappingStatus::Provisional,
        capabilities: Capabilities {
            in_camera_raw_conversion: draft.capture(Cap::InCameraRawConversion),
            heif: draft.capture(Cap::HeifCapture),
            jpeg_color_spaces,
        },
    })?;
    validate_body(&body).map_err(|errors| DraftError::Document(format!("{errors:?}")))?;
    let firmware = draft.firmware()?;
    let native_sims = draft.native()?;
    let colour = families(&native_sims, false);
    let mono = families(&native_sims, true);
    let (exposure_modes, dr) = draft.dynamic_range()?;
    let mut controls = vec![dr];
    for (cap, key, tag) in [
        (Cap::HighlightTone, "highlight_tone", FujiTag::HighlightTone),
        (Cap::ShadowTone, "shadow_tone", FujiTag::ShadowTone),
    ] {
        if let Some(domain) = draft.numeric(cap) {
            controls.push(
                Control::new(key, domain, Mapping::scaled(tag, -16))
                    .render(&[Affect::Tone], Some(Stage::Tone)),
            );
        }
    }
    if let Some(domain) = draft.numeric(Cap::ExposureCompensation) {
        let mut control = Control::new(
            "exposure_compensation",
            domain,
            Mapping {
                tag: "ExposureCompensation",
                component: None,
                encoding: Encoding::Linear { scale: 3 },
                fallback: None,
            },
        );
        control.affects = &[Affect::Exposure];
        control.stage = Some(Stage::Tone);
        controls.push(control);
    }
    if !colour.is_empty() {
        if let Some(domain) = draft.numeric(Cap::Saturation) {
            let raw = (0..=0x4e0).filter_map(|raw| match ColorSaturation::from_raw(raw)? {
                ColorSaturation::Step(step) => Some((step, i64::from(raw))),
                _ => None,
            });
            controls.push(
                Control::new("color", domain, Mapping::table(FujiTag::Saturation, raw))
                    .render(&[Affect::Chroma], Some(Stage::Color))
                    .scope(&colour),
            );
        }
        for (cap, key, tag) in [
            (
                Cap::ColorChromeEffect,
                "color_chrome_effect",
                FujiTag::ColorChromeEffect,
            ),
            (
                Cap::ColorChromeFxBlue,
                "color_chrome_fx_blue",
                FujiTag::ColorChromeFxBlue,
            ),
        ] {
            if let Some((menu, default)) = draft.enums(cap) {
                controls.push(
                    Control::new(
                        key,
                        menu_domain(menu, default, false),
                        Mapping::table(tag, table(64, strength, strength_name)),
                    )
                    .render(&[Affect::Chroma, Affect::Lightness], Some(Stage::Color))
                    .scope(&colour),
                );
            }
        }
    }
    for (component, label, key) in [(0, "R", "wb_shift_r"), (1, "B", "wb_shift_b")] {
        if let Some(domain) = draft.axis(Cap::WhiteBalanceShift, label) {
            let mut mapping = Mapping::scaled(FujiTag::WhiteBalanceFineTune, 20);
            mapping.component = Some(component);
            controls
                .push(Control::new(key, domain, mapping).render(&[Affect::Wb], Some(Stage::Color)));
        }
    }
    let mut filter = Vec::new();
    let mut filter_raw = Vec::new();
    let mut filter_values = Vec::new();
    for (sim, key) in [
        ("", "none"),
        ("_ye", "yellow"),
        ("_r", "red"),
        ("_g", "green"),
    ] {
        let mut present = false;
        for family in &mono {
            if !native_sims
                .iter()
                .any(|sim| sim.look == *family && sim.key.as_str().ends_with("_ye"))
            {
                continue;
            }
            if let Some(entry) = native_sims.iter().find(|entry| {
                entry.look == *family
                    && entry.key.as_str().strip_prefix(family.as_str()) == Some(sim)
            }) {
                if !filter.contains(family) {
                    filter.push(family.clone());
                }
                filter_raw.push((key, entry.makernote.value.0 as i64));
                present = true;
            }
        }
        if present {
            filter_values.push(key);
        }
    }
    if !filter.is_empty() {
        controls.push(
            Control::new(
                "mono_filter",
                Domain::Enum {
                    values: filter_values,
                    default: "none",
                },
                Mapping::table(FujiTag::Saturation, filter_raw),
            )
            .render(&[Affect::Tint], None)
            .scope(&filter),
        );
    }
    let mut toning = Vec::new();
    if let (Some(wc), Some(mg)) = (
        draft.axis(Cap::MonochromeToning, "WC"),
        draft.axis(Cap::MonochromeToning, "MG"),
    ) && !filter.is_empty()
    {
        toning.clone_from(&filter);
        for (key, tag, domain) in [
            ("bw_adjustment", FujiTag::BwAdjustment, wc),
            ("bw_magenta_green", FujiTag::BwMagentaGreen, mg),
        ] {
            controls.push(
                Control::new(key, domain, Mapping::scaled(tag, 1))
                    .render(&[Affect::Tint], None)
                    .scope(&toning),
            );
        }
    }
    if let Some((menu, default)) = draft.enums(Cap::Grain) {
        let raw = table(
            64,
            |raw| decode_grain_roughness(i32::from(raw)),
            |value| {
                Some(match value {
                    GrainRoughness::Off => "off",
                    GrainRoughness::Weak | GrainRoughness::WeakSmall => "weak",
                    GrainRoughness::Strong | GrainRoughness::StrongSmall => "strong",
                })
            },
        );
        controls.push(
            Control::new(
                "grain",
                menu_domain(menu, default, false),
                Mapping::table(FujiTag::GrainEffectRoughness, raw),
            )
            .spatial(Tolerance::Neutral([Scalar::Enum("off")])),
        );
    }
    let grain_size = if let Some((menu, default)) = draft.enums(Cap::GrainSize) {
        let raw = table(32, decode_grain_size, |value| {
            Some(match value {
                GrainSize::Off => "off",
                GrainSize::Small => "small",
                GrainSize::Large => "large",
            })
        });
        controls.push(
            Control::new(
                "grain_size",
                menu_domain(menu, default, true),
                Mapping::table(FujiTag::GrainEffectSize, raw),
            )
            .spatial(Tolerance::Neutral([Scalar::Enum("off")])),
        );
        true
    } else {
        false
    };
    if let Some(domain) = draft.numeric(Cap::Clarity) {
        controls.push(
            Control::new("clarity", domain, Mapping::scaled(FujiTag::Clarity, 1000))
                .spatial(Tolerance::Neutral([Scalar::Int(0)])),
        );
    }
    if let Some(domain) = draft.numeric(Cap::NoiseReduction) {
        let raw = (0..=0x2e0).filter_map(|raw| match decode_noise_reduction(raw)? {
            NoiseReduction::Step(step) => Some((step, i64::from(raw))),
            _ => None,
        });
        controls.push(
            Control::new(
                "noise_reduction",
                domain,
                Mapping::table(FujiTag::NoiseReduction, raw),
            )
            .spatial(Tolerance::Any("any")),
        );
    }
    if let Some(domain) = draft.numeric(Cap::Sharpening) {
        let raw = (0..=0x84).filter_map(|raw| match decode_sharpness(raw)? {
            Sharpness::Step(step) => Some((step, i64::from(raw))),
            _ => None,
        });
        controls.push(
            Control::new("sharpness", domain, Mapping::table(FujiTag::Sharpness, raw))
                .spatial(Tolerance::Any("any")),
        );
    }
    for cap in [
        Cap::DynamicRangePriority,
        Cap::SmoothSkinEffect,
        Cap::CreativeFilters,
    ] {
        if draft.capture(cap) {
            draft
                .missing
                .push(format!("{cap}: no supported settings mapping"));
        }
    }
    let solve_plan = [Stage::Tone, Stage::Color]
        .into_iter()
        .map(|stage| Solve {
            stage,
            controls: controls
                .iter()
                .filter(|control| control.stage == Some(stage))
                .map(|control| control.key)
                .collect(),
        })
        .filter(|solve| !solve.controls.is_empty())
        .collect();
    let monochrome = (!mono.is_empty()).then_some(Monochrome {
        families: mono,
        filter,
        toning,
        grain_size,
    });
    let schema = serde_norway::to_string(&Schema {
        body: &camera.id,
        epochs: vec![Epoch {
            id: 1,
            firmware,
            native_sims,
            monochrome,
            exposure_modes,
            controls,
            solve_plan,
        }],
    })?;
    validate_control_schema(&schema)
        .map_err(|errors| DraftError::Document(format!("{errors:?}")))?;
    let transform = crate::pinned_transform::rawler_transform(&camera.id)?;
    if transform.is_none() {
        draft.missing.push(
            "input transform: no usable A/D65 matrix in the pinned rawler camera database"
                .to_owned(),
        );
    }
    Ok(BodyDraft {
        body,
        schema,
        transform,
        missing: draft.missing,
        manual_digest: Some(camera.definition_digest()),
    })
}

pub(crate) fn unmapped(id: &BodyId, make: &str, model: &str) -> Result<BodyDraft, DraftError> {
    Ok(BodyDraft {
        body: serde_norway::to_string(&Body {
            id: id.clone(),
            make: make.trim().to_owned(),
            model: model.trim().to_owned(),
            exif_aliases: Vec::new(),
            kind: BodyKind::Camera,
            status: BodyStatus::Active,
            mapping_status: MappingStatus::Provisional,
            capabilities: Capabilities {
                in_camera_raw_conversion: false,
                jpeg_color_spaces: Vec::new(),
                heif: false,
            },
        })?,
        schema: serde_norway::to_string(&Schema {
            body: id,
            epochs: Vec::new(),
        })?,
        transform: crate::pinned_transform::rawler_transform(id)?,
        missing: vec!["camera settings mapping".to_owned()],
        manual_digest: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn x100vi() -> ManualCamera {
        looklab_schema::validate_manual_catalog(include_str!(
            "../../../data/manuals/fujifilm-x100vi.yaml"
        ))
        .unwrap()
        .cameras
        .remove(0)
    }

    #[test]
    fn x100vi_derives_the_manual_domains() {
        let draft = derive(&x100vi()).unwrap();
        let body = validate_body(&draft.body).unwrap();
        assert_eq!(body.mapping_status, MappingStatus::Provisional);
        assert!(draft.transform.is_some());
        let schema = validate_control_schema(&draft.schema).unwrap();
        let [epoch] = schema.epochs.as_slice() else {
            panic!("one firmware epoch")
        };
        assert_eq!(epoch.firmware.to.as_str(), "1.31");
        assert_eq!(epoch.native_sims.len(), 20);
        for (key, min, max, step) in [
            ("highlight_tone", "-2", "4", "1/2"),
            ("shadow_tone", "-2", "4", "1/2"),
            ("color", "-4", "4", "1"),
            ("exposure_compensation", "-5", "5", "1/3"),
            ("wb_shift_r", "-9", "9", "1"),
            ("wb_shift_b", "-9", "9", "1"),
            ("bw_adjustment", "-18", "18", "1"),
            ("bw_magenta_green", "-18", "18", "1"),
            ("clarity", "-5", "5", "1"),
            ("noise_reduction", "-4", "4", "1"),
            ("sharpness", "-4", "4", "1"),
        ] {
            let control = epoch
                .controls
                .iter()
                .find(|c| c.key.as_str() == key)
                .unwrap();
            let range = control.range.as_ref().unwrap();
            assert_eq!(range.min, Rational::parse(min).unwrap(), "{key}");
            assert_eq!(range.max, Rational::parse(max).unwrap(), "{key}");
            assert_eq!(control.step, Rational::parse(step).ok(), "{key}");
        }
        let dr = epoch
            .controls
            .iter()
            .find(|c| c.key.as_str() == "dynamic_range")
            .unwrap();
        let thresholds: BTreeMap<_, _> = dr
            .constraints
            .as_ref()
            .unwrap()
            .min_iso
            .iter()
            .map(|(key, minimum)| (key.as_str(), *minimum))
            .collect();
        assert_eq!(thresholds, BTreeMap::from([("dr200", 250), ("dr400", 500)]));
    }

    #[test]
    fn a_missing_transform_does_not_block_derivation() {
        let mut camera = x100vi();
        camera.id = BodyId::new("fujifilm/test-not-in-rawler").unwrap();
        camera.model = "Test not in rawler".to_owned();
        let draft = derive(&camera).unwrap();
        assert_eq!(validate_body(&draft.body).unwrap().id, camera.id);
        assert_eq!(
            validate_control_schema(&draft.schema).unwrap().body,
            camera.id
        );
        assert!(draft.transform.is_none());
        assert!(
            draft
                .missing
                .iter()
                .any(|source| source.starts_with("input transform:"))
        );
    }
}
