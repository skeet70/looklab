// SPDX-License-Identifier: AGPL-3.0-or-later
//! Camera recipes and pinned, locally computed results.

use crate::data::{self, Load};
use crate::webauthn::encode_base64url;
use crate::worker::MatchWorker;
use crate::{match_data, ui};
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::hooks::{use_params_map, use_query_map};
use looklab_match::{
    AssessmentStatus, Permalink, ReachabilityStatus, ResponseBandBasis, SettingsSupport,
};
use looklab_match_presentation::{
    OVERALL_MATCH_UNCERTAINTY_UNMEASURED, setting_adjustment_uncertainty_text,
};
use looklab_schema::BodyId;
use looklab_wasm::{MatchInputs, MatchReply, decode_match_reply, encode_match_request};
use std::sync::Arc;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

#[wasm_bindgen(inline_js = r#"
export function copyRecipe(text) { return navigator.clipboard.writeText(text); }
export function readRecipes(profile) { return localStorage.getItem('looklab-recipes-' + profile) || '[]'; }
export function writeRecipes(profile, text) { localStorage.setItem('looklab-recipes-' + profile, text); }
export function previewPaint() { return new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))); }
"#)]
extern "C" {
    #[wasm_bindgen(js_name = copyRecipe)]
    fn copy_recipe(text: &str) -> js_sys::Promise;
    #[wasm_bindgen(catch, js_name = readRecipes)]
    fn read_recipes(profile: &str) -> Result<String, JsValue>;
    #[wasm_bindgen(catch, js_name = writeRecipes)]
    fn write_recipes(profile: &str, text: &str) -> Result<(), JsValue>;
    #[wasm_bindgen(js_name = previewPaint)]
    fn preview_paint() -> js_sys::Promise;
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Application {
    #[default]
    Camera,
    Card,
    Software,
}

impl Application {
    fn from_query(value: Option<&str>) -> Self {
        match value {
            Some("card") => Self::Card,
            Some("software") => Self::Software,
            _ => Self::Camera,
        }
    }
}

/// What the published catalog can offer the match wizard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatchAvailability {
    /// At least one public look has a matchable version that permits new outputs.
    Matchable,
    /// Public looks are published, but none can be matched with current evidence.
    PreviewOnly,
    /// No public look has a published version.
    NoPublishedLooks,
}

impl MatchAvailability {
    fn of(index: &looklab_publish::SiteIndex) -> Self {
        if super::looks::CatalogAvailability::of(index)
            == super::looks::CatalogAvailability::NoPublishedLooks
        {
            return Self::NoPublishedLooks;
        }
        if index.looks.iter().any(|look| {
            look.visibility == looklab_publish::LookVisibility::Public
                && crate::selection::catalog_version(look)
                    .is_some_and(|version| version.matchable && version.permits_new_outputs())
                && crate::selection::catalog_scope(look, index).0
                    != looklab_publish::SelectionScope::Unassessed
        }) {
            Self::Matchable
        } else {
            Self::PreviewOnly
        }
    }
}

fn camera_output_encodings(
    body: &looklab_publish::BodyPage,
) -> Vec<looklab_schema::OutputEncoding> {
    let mut choices = vec![looklab_schema::OutputEncoding::Srgb];
    for space in &body.capabilities.jpeg_color_spaces {
        if let Ok(encoding) = looklab_schema::OutputEncoding::parse(space)
            && !choices.contains(&encoding)
        {
            choices.push(encoding);
        }
    }
    choices
}

fn output_encoding_label(encoding: looklab_schema::OutputEncoding) -> &'static str {
    match encoding {
        looklab_schema::OutputEncoding::Srgb => "sRGB",
        looklab_schema::OutputEncoding::AdobeRgb => "Adobe RGB",
        looklab_schema::OutputEncoding::Rec2020 => "Rec. 2020",
        looklab_schema::OutputEncoding::DisplayP3 => "Display P3",
        looklab_schema::OutputEncoding::ProPhoto => "ProPhoto RGB",
    }
}

fn reachability_text(reachability: &looklab_wasm::dto::ReachabilityDto) -> String {
    let base = if reachability.assessed == 0 {
        match reachability.status {
            ReachabilityStatus::NoRecipeFound => format!(
                "No recipe stays close at every point we could render: {} of {} points are within {:.1} ΔE. We could not check the target's uncertainty or these colours.",
                reachability.within_tolerance, reachability.evaluated, reachability.tolerance
            ),
            _ => "We could not check how close this recipe stays: the target's uncertainty and these colours are not covered by a check yet.".to_owned(),
        }
    } else {
        match reachability.status {
            ReachabilityStatus::Reachable => format!(
                "One recipe is predicted to stay close at every point checked ({} of {}).",
                reachability.within_assessed, reachability.declared
            ),
            ReachabilityStatus::Partial => format!(
                "One recipe is predicted to stay close at {} of {} points checked.",
                reachability.within_assessed, reachability.declared
            ),
            ReachabilityStatus::NoRecipeFound => format!(
                "No recipe stays close at every point checked: {} of {} points are within {:.1} ΔE.",
                reachability.within_assessed, reachability.assessed, reachability.tolerance
            ),
            ReachabilityStatus::Unassessed => {
                "We could not check how close this recipe stays across these points yet.".to_owned()
            }
        }
    };
    let rendered = format!(
        "Across the colours we could render, {} of {} points are within {:.1} ΔE.",
        reachability.within_tolerance, reachability.evaluated, reachability.tolerance
    );
    let settings = match reachability.settings {
        SettingsSupport::Assessed => "settings checked",
        SettingsSupport::Extrapolated => "settings extrapolated",
        SettingsSupport::Missing => "settings missing",
    };
    let domain = if reachability.domain_assessed {
        "colours covered by a check"
    } else {
        "colours not covered by a check"
    };
    let uncertainty = match reachability.uncertainty {
        AssessmentStatus::Assessed => "target uncertainty checked",
        AssessmentStatus::Partial => "target uncertainty partly checked",
        AssessmentStatus::Unassessed => "target uncertainty not checked",
    };
    format!("{base} {rendered} What we could check: {settings}, {domain}, {uncertainty}.")
}

fn joint_uncertainty_text(status: AssessmentStatus) -> &'static str {
    match status {
        AssessmentStatus::Assessed => {
            "Joint uncertainty between the prediction and the target is checked."
        }
        AssessmentStatus::Partial => {
            "Joint uncertainty between the prediction and the target is partly checked."
        }
        AssessmentStatus::Unassessed => {
            "Joint uncertainty between the prediction and the target is not checked: no shared uncertainty estimate is available."
        }
    }
}

#[derive(Clone)]
struct MatchCompletion {
    reply: MatchReply,
    inputs: MatchInputs,
    scope: looklab_publish::SelectionScope,
    blockers: Vec<String>,
    camera_model_provenance: looklab_publish::CameraModelProvenance,
}
#[component]
pub fn MatchPage() -> impl IntoView {
    let query = use_query_map();
    let state = RwSignal::new(Load::<looklab_publish::SiteIndex>::Loading);
    let camera = RwSignal::new(None::<BodyId>);
    let body = RwSignal::new(None::<looklab_publish::BodyPage>);
    let camera_error = RwSignal::new(None::<String>);
    let selected = RwSignal::new(None::<looklab_model::file::Slug>);
    let epoch = RwSignal::new(None::<u32>);
    let emphasis = RwSignal::new(looklab_match::Emphasis::Balanced);
    let step = RwSignal::new(ui::StepIndex(0));
    let furthest = RwSignal::new(ui::StepIndex(0));
    let application = RwSignal::new(Application::Camera);
    let scene = RwSignal::new(None::<Arc<looklab_publish::PreparedScene>>);
    let scene_error = RwSignal::new(None::<String>);
    let auto_run = RwSignal::new(false);
    let running = RwSignal::new(false);
    let reply = RwSignal::new(None::<MatchCompletion>);
    let error = RwSignal::new(None::<String>);
    let blockers = RwSignal::new(Vec::<String>::new());
    let mode = RwSignal::new(looklab_publish::SelectionScope::Qualified);
    let target_version = RwSignal::new(None::<String>);
    let wb_modes = RwSignal::new(Vec::<looklab_schema::WbModeKey>::new());
    let firmwares = RwSignal::new(Vec::<looklab_schema::FirmwareId>::new());
    let wb_choice = RwSignal::new(None::<looklab_schema::WbModeKey>);
    let fw_choice = RwSignal::new(None::<looklab_schema::FirmwareId>);
    let fw_unmeasured = RwSignal::new(false);
    let fw_typed = RwSignal::new(String::new());
    let fw_typed_error = RwSignal::new(None::<String>);
    let modes_ready = RwSignal::new(false);
    let firmware_choice_required = RwSignal::new(false);
    let fw_ranges = Signal::derive(move || {
        let page = body.get()?;
        Some((match_data::epoch_ranges(&page).ok()?, epoch.get()?))
    });
    let output_encoding = RwSignal::new(looklab_schema::OutputEncoding::Srgb);
    let run = Callback::new(move |()| {
        if application.get_untracked() != Application::Camera {
            return;
        }
        if running.get_untracked() {
            return;
        }
        let Some(camera_id) = camera.get_untracked() else {
            return;
        };
        let Some(slug) = selected.get_untracked() else {
            return;
        };
        let emphasis_value = emphasis.get_untracked();
        let Some(epoch_value) = epoch.get_untracked() else {
            return;
        };
        if !body
            .get_untracked()
            .is_some_and(|page| page.id == camera_id)
        {
            return;
        }
        let application_value = application.get_untracked();
        let mode_value = mode.get_untracked();
        let wb_value = wb_choice.get_untracked();
        let fw_value = fw_choice.get_untracked();
        let fw_unmeasured_value = fw_unmeasured.get_untracked();
        let output_value = output_encoding.get_untracked();
        running.set(true);
        error.set(None);
        blockers.set(Vec::new());
        spawn_local(async move {
            let result = async {
                let index = data::index().await?;
                let requested = query.get_untracked().get("version");
                let look = index
                    .looks
                    .iter()
                    .find(|look| look.slug == slug)
                    .ok_or("This look is not in the published catalog.")?;
                let entry = match requested.as_deref() {
                    Some(version) => look
                        .versions
                        .iter()
                        .find(|entry| entry.version.as_str() == version),
                    None => crate::selection::catalog_version(look),
                }
                .ok_or("Choose a published look that can be matched.")?;
                if !entry.matchable {
                    return Err("This version is a preview only and cannot be matched.".to_owned());
                }
                if !entry.permits_new_outputs() {
                    return Err("This version can no longer be used for matching.".to_owned());
                }
                let (scope, scope_blockers) =
                    crate::selection::catalog_version_scope(look, &entry.version, &index);
                if scope == looklab_publish::SelectionScope::Unassessed {
                    return Err(scope_blockers.first().cloned().unwrap_or_else(|| {
                        "This version has not been checked for these settings.".to_owned()
                    }));
                }
                let version = entry.version.to_string();
                target_version.set(Some(version.clone()));
                let loaded = data::match_version(slug.as_str(), &version).await?;
                let page = data::look(slug.as_str()).await?;
                let Some(body_page) = body.get_untracked() else {
                    return Err("Your camera settings are still loading.".to_owned());
                };
                let candidates = match_data::inputs_for_camera(match_data::MatchRequest {
                    version: &loaded,
                    page: &page,
                    body_page: &body_page,
                    camera: &camera_id,
                    emphasis: &emphasis_value,
                    epoch: epoch_value,
                    seed: looklab_match::PERMALINK_SEED,
                    mode: mode_value,
                    wb_mode: wb_value,
                    firmware: fw_value,
                    firmware_unmeasured: fw_unmeasured_value,
                    output_encoding: output_value,
                })
                .await?;
                let mut best: Option<MatchCompletion> = None;
                let mut failure = None;
                for scoped in candidates {
                    let reply = match match_worker(&scoped.inputs).await {
                        Ok(reply) => reply,
                        Err(error) => {
                            failure.get_or_insert(error);
                            continue;
                        }
                    };
                    let Some(first) = reply.results.first() else {
                        continue;
                    };
                    if best.as_ref().is_none_or(|best| {
                        let best = &best.reply.results[0];
                        first
                            .objective
                            .total_cmp(&best.objective)
                            .then_with(|| first.sim.cmp(&best.sim))
                            .is_lt()
                    }) {
                        best = Some(MatchCompletion {
                            reply,
                            inputs: scoped.inputs,
                            scope: scoped.scope,
                            blockers: scoped.blockers,
                            camera_model_provenance: scoped.camera_model_provenance,
                        });
                    }
                }
                best.ok_or_else(|| {
                    failure.unwrap_or_else(|| "No camera settings matched this look.".to_owned())
                })
            }
            .await;
            if camera.is_disposed() {
                return;
            }
            running.set(false);
            if camera.get_untracked().as_ref() != Some(&camera_id)
                || selected.get_untracked().as_ref() != Some(&slug)
                || epoch.get_untracked() != Some(epoch_value)
                || emphasis.get_untracked() != emphasis_value
                || application.get_untracked() != application_value
            {
                return;
            }
            match result {
                Ok(value) => reply.set(Some(value)),
                Err(message) => error.set(Some(message)),
            }
        });
    });
    Effect::new(move |_| {
        let prefill = query.get_untracked();
        application.set(Application::from_query(prefill.get("apply").as_deref()));
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            match data::index().await {
                Ok(index) => {
                    let chosen_camera = prefill.get("camera").and_then(|id| {
                        index
                            .bodies
                            .iter()
                            .find(|body| body.id.as_str() == id)
                            .map(|body| body.id.clone())
                    });
                    let chosen_look = prefill.get("look").and_then(|slug| {
                        index
                            .looks
                            .iter()
                            .find(|look| look.slug.as_str() == slug)
                            .map(|look| look.slug.clone())
                    });
                    selected.set(chosen_look.clone().or_else(|| {
                        index
                            .looks
                            .iter()
                            .find(|look| look.visibility == looklab_publish::LookVisibility::Public)
                            .map(|look| look.slug.clone())
                    }));
                    let photo = index
                        .scenes
                        .iter()
                        .find(|scene| scene.kind == looklab_publish::SceneKind::Photo)
                        .map(|scene| scene.name.clone());
                    auto_run.set(chosen_camera.is_some() && chosen_look.is_some());
                    camera.set(chosen_camera);
                    state.set(Load::Ready(index));
                    match photo {
                        Some(name) => match data::scene_thumbnail(name.as_str()).await {
                            Ok(value) => scene.set(Some(Arc::new(value))),
                            Err(error) => scene_error.set(Some(error)),
                        },
                        None => scene_error.set(Some("No sample photos are published.".to_owned())),
                    }
                }
                Err(message) => state.set(Load::Failed(message)),
            }
        });
    });
    Effect::new(move |_| {
        let chosen = camera.get();
        body.set(None);
        epoch.set(None);
        camera_error.set(None);
        if application.get() != Application::Camera {
            return;
        }
        let Some(chosen) = chosen else {
            return;
        };
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            match camera_page(&chosen).await {
                Ok(value) => {
                    let Some(newest) = value.epochs.last() else {
                        camera_error.set(Some(
                            "No supported firmware versions are published for this camera."
                                .to_owned(),
                        ));
                        return;
                    };
                    epoch.set(Some(newest.id));
                    body.set(Some(value));
                }
                Err(error) => camera_error.set(Some(error)),
            }
        });
    });
    let camera_ready = Signal::derive(move || {
        let selected_camera = camera.get();
        selected.get().is_some()
            && epoch.get().is_some()
            && body
                .get()
                .is_some_and(|page| Some(&page.id) == selected_camera.as_ref())
            && modes_ready.get()
    });
    let choices_ready = Signal::derive(move || {
        camera_ready.get()
            && (!firmware_choice_required.get()
                || fw_choice.get().is_some()
                || (fw_unmeasured.get() && fw_typed_error.get().is_none()))
            && (wb_modes.get().len() <= 1 || wb_choice.get().is_some())
    });
    Effect::new(move |_| {
        let page = body.get();
        let epoch_value = epoch.get();
        modes_ready.set(false);
        firmware_choice_required.set(false);
        wb_modes.set(Vec::new());
        firmwares.set(Vec::new());
        wb_choice.set(None);
        fw_choice.set(None);
        fw_unmeasured.set(false);
        fw_typed.set(String::new());
        fw_typed_error.set(None);
        let (Some(page), Some(epoch_value)) = (page, epoch_value) else {
            return;
        };
        camera_error.set(None);
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            let modes = match data::index().await {
                Ok(index) => data::bundle_modes(&index, &page, epoch_value).await,
                Err(error) => Err(error),
            };
            match modes {
                Ok(modes) => {
                    let required = modes.needs_firmware_choice();
                    firmware_choice_required.set(required);
                    wb_choice.set((modes.wb.len() == 1).then(|| modes.wb[0].clone()));
                    fw_choice.set(
                        (modes.firmware.len() == 1 && !required).then(|| modes.firmware[0].clone()),
                    );
                    wb_modes.set(modes.wb);
                    firmwares.set(modes.firmware);
                    modes_ready.set(true);
                }
                Err(error) => camera_error.set(Some(error)),
            }
        });
    });
    Effect::new(move |_| {
        if application.get() == Application::Camera && auto_run.get() && camera_ready.get() {
            if choices_ready.get() {
                auto_run.set(false);
                run.run(());
            } else {
                step.set(ui::StepIndex(1));
                furthest.set(ui::StepIndex(1));
            }
        }
    });
    view! {
        <div class="match-page">
        <header class="match-heading">
            <p class="eyebrow">"Tuned for your camera"</p>
            <h1>"Get the look"</h1>
            <p class="lede">"Dial it in. Take it out into the world."</p>
        </header>
        <OutputMethodPicker application on_change=Callback::new(move |choice| {
            application.set(choice);
            reply.set(None);
            error.set(None);
            auto_run.set(false);
            step.set(ui::StepIndex(0));
            furthest.set(ui::StepIndex(0));
        })/>
        {move || if let Some(value) = reply.get() { view! {
            <button class="secondary" on:click=move |_| reply.set(None)>
                "Change choices"
            </button>
            <MatchResult reply=value.reply inputs=value.inputs application=application.get() scope=value.scope blockers=value.blockers camera_model_provenance=value.camera_model_provenance/>
        }.into_any() } else { match state.get() {
            Load::Loading => ui::loading().into_any(), Load::Failed(error) => ui::failure(&error).into_any(),
            Load::Ready(index) => {
                crate::prefetch::route_rendered();
                // Non-camera output resolves and validates its own target, independent of camera availability.
                if application.get() != Application::Camera {
                    let requested = match query.get_untracked().get("version")
                        .map(looklab_model::file::LookVersion::new).transpose()
                    {
                        Ok(version) => version,
                        Err(error) => return ui::failure(&format!("That version is not available. {error}")).into_any(),
                    };
                    return view! {
                        <TargetOutput index selected scene application=application.get() requested/>
                    }.into_any();
                }
                let availability = MatchAvailability::of(&index);
                if availability == MatchAvailability::NoPublishedLooks {
                    return ui::no_published_looks().into_any();
                }
                if availability == MatchAvailability::PreviewOnly {
                    return view! {
                        <ui::EmptyState title="No looks are ready for matching yet".to_owned() message="Matching becomes available when a look has enough supported data. Share RAW and JPEG pairs to help build it.".to_owned()>
                            <p class="field-row">
                                <a class="button" href=crate::base::site_url("/contribute")>"Share photos you already have"</a>
                                <a href=crate::base::site_url("/about/how-it-works")>"How looks are made →"</a>
                            </p>
                        </ui::EmptyState>
                    }.into_any();
                }
                let items = index.looks.iter().filter(|look| look.visibility == looklab_publish::LookVisibility::Public).filter_map(|look| {
                    let version = crate::selection::catalog_version(look).filter(|version| version.matchable && version.permits_new_outputs())?;
                    let (scope, blockers) = crate::selection::catalog_scope(look, &index);
                    if scope == looklab_publish::SelectionScope::Unassessed {
                        return None;
                    }
                    Some(ui::LookCardItem {
                        slug: look.slug.clone(), version: version.version.clone(), name: look.name.clone(),
                        origin: ui::LookOrigin::BuiltIn { cameras: index.bodies.iter().filter(|body| body.looks.contains(&look.slug)).map(|body| format!("{} {}", body.make, body.model)).collect() },
                        character: String::new(), status: version.status, scope, blockers, evidence: None, lut: None,
                    })
                }).collect::<Vec<_>>();
                let items = StoredValue::new(items);
                view! {
                    <fieldset class="match-wizard" aria-label="Look choices" disabled=move || running.get()>
                    <ui::Stepper
                        steps=vec![
                            ui::WizardStep { title: "Your camera".into(), summary: None },
                            ui::WizardStep { title: "The look".into(), summary: None },
                        ]
                        current=step
                        furthest
                        can_advance=Signal::derive(move || !running.get() && if step.get().0 == 0 { camera_ready.get() } else { choices_ready.get() })
                        locked=running
                        on_finish=run
                        finish_label="Get my settings".to_owned()
                    >
                    <section class="match-step" hidden=move || step.get().0 != 0>
                        <h2>"What do you shoot?"</h2>
                        <ui::CameraPicker cameras=index.bodies selected=camera/>
                        {move || (camera.get().is_some() && !modes_ready.get() && camera_error.get().is_none())
                            .then(|| view! { <p role="status">"Loading camera settings…"</p> })}
                        {move || camera_error.get().map(|error| view! {
                            <p role="alert">
                                "Your camera settings could not load. Choose the camera again or check your connection."
                            </p>
                            <ui::Disclosure summary="Camera details".to_owned()>
                                <p>{error}</p>
                            </ui::Disclosure>
                        })}
                        {move || body.get().filter(|body| body.epochs.len() > 1).map(|body| view! {
                            <label>
                                "Which firmware is on your camera?"
                                <select
                                    prop:value=move || epoch.get().map(|value| value.to_string()).unwrap_or_default()
                                    on:change=move |event| epoch.set(event_target_value(&event).parse().ok())
                                >
                                    {body.epochs.into_iter().map(|range| view! {
                                        <option value=range.id.to_string()>
                                            {format!("Firmware versions {} to {}", range.firmware_from, range.firmware_to)}
                                        </option>
                                    }).collect_view()}
                                </select>
                            </label>
                            <p class="muted">"Not sure? Pick the newest. This is an early estimate for the selected firmware range."</p>
                        })}
                        {move || body.get().map(|body| {
                            let choices = camera_output_encodings(&body);
                            if choices.len() <= 1 {
                                view! {
                                    <p class="muted">{format!("Camera output encoding: {}.", output_encoding_label(choices[0]))}</p>
                                }.into_any()
                            } else {
                                view! {
                                    <label>
                                        "Which camera output encoding do you shoot?"
                                        <select
                                            prop:value=move || output_encoding.get().as_str().to_owned()
                                            on:change=move |event| {
                                                if let Ok(value) = looklab_schema::OutputEncoding::parse(&event_target_value(&event)) {
                                                    output_encoding.set(value);
                                                }
                                            }
                                        >
                                            {choices.into_iter().map(|choice| view! {
                                                <option value=choice.as_str().to_owned()>{output_encoding_label(choice)}</option>
                                            }).collect_view()}
                                        </select>
                                    </label>
                                    <p class="muted">"sRGB is the default recipe output. Adobe RGB is only offered when this camera records it."</p>
                                }.into_any()
                            }
                        })}
                    </section>
                    <section class="match-step" hidden=move || step.get().0 != 1>
                        <h2>"Which look?"</h2>
                        <p>{move || items.with_value(|items| {
                            items.iter().find(|item| Some(&item.slug) == selected.get().as_ref())
                                .map(|item| item.name.clone())
                        })}</p>
                        {move || view! {
                            <ui::LookPicker
                                items=items.get_value()
                                scene=scene.get()
                                on_select=Callback::new(move |item: ui::LookCardItem| selected.set(Some(item.slug)))
                            />
                        }}
                        {move || scene_error.get().map(|error| view! {
                            <p role="status">"Look thumbnails could not load. You can still choose a look."</p>
                            <ui::Disclosure summary="Thumbnail details".to_owned()>
                                <p>{error}</p>
                            </ui::Disclosure>
                        })}
                        <ui::Disclosure summary="What matters most?".to_owned()>
                            <label>
                                "Emphasis"
                                <select on:change=move |event| {
                                    if let Some(value) = looklab_match::Emphasis::parse(&event_target_value(&event)) {
                                        emphasis.set(value);
                                    }
                                }>
                                    <option value="balanced">"Balanced"</option>
                                    <option value="skin">"Skin tones"</option>
                                    <option value="landscape">"Landscapes"</option>
                                    <option value="product">"Products"</option>
                                </select>
                            </label>
                        </ui::Disclosure>
                        {move || {
                            let modes = wb_modes.get();
                            if modes.len() <= 1 {
                                return modes.first().map(|mode| view! {
                                    <p class="muted">{format!("White balance: {}", mode.as_str())}</p>
                                }).into_any();
                            }
                            view! {
                                <label>
                                    "Which white balance did you shoot?"
                                    <select on:change=move |event| {
                                        wb_choice.set(looklab_schema::WbModeKey::new(event_target_value(&event)).ok());
                                    }>
                                        <option value="">"Choose one"</option>
                                        {modes.into_iter().map(|mode| view! {
                                            <option value=mode.as_str().to_owned()>{mode.as_str().to_owned()}</option>
                                        }).collect_view()}
                                    </select>
                                </label>
                            }.into_any()
                        }}
                        {move || {
                            let firmwares = firmwares.get();
                            let ranges = fw_ranges.get();
                            let range = ranges
                                .as_ref()
                                .and_then(|(ranges, epoch)| ranges.range(*epoch).cloned());
                            let range_text = range
                                .as_ref()
                                .map(|range| format!("{}–{}", range.from.as_str(), range.to.as_str()));
                            if firmwares.is_empty() || (firmwares.len() == 1 && !firmware_choice_required.get()) {
                                return firmwares.first().map(|firmware| {
                                    let version = firmware.version.as_str().to_owned();
                                    let text = match (&range, &range_text) {
                                        (Some(range), Some(range_text)) if range.from != range.to => format!(
                                            "Measured on firmware {version}. Your camera's firmware range ({range_text}) uses this model; other versions in that range have not been measured separately."
                                        ),
                                        _ => format!("Firmware: {version}."),
                                    };
                                    view! { <p class="muted">{text}</p> }
                                }).into_any();
                            }
                            let other = "Another version (not measured)".to_owned();
                            let measured = firmwares.clone();
                            view! {
                                <label>
                                    "Which firmware is on your camera?"
                                    <select
                                        prop:value=move || if fw_unmeasured.get() {
                                            UNMEASURED_CHOICE.to_owned()
                                        } else {
                                            fw_choice.get().map(|firmware| firmware.as_text()).unwrap_or_default()
                                        }
                                        on:change=move |event| {
                                            let value = event_target_value(&event);
                                            fw_typed.set(String::new());
                                            fw_typed_error.set(None);
                                            fw_unmeasured.set(value == UNMEASURED_CHOICE);
                                            fw_choice.set(looklab_schema::FirmwareId::parse(&value).ok());
                                        }
                                    >
                                        <option value="">"Choose one"</option>
                                        {firmwares.into_iter().map(|firmware| view! {
                                            <option value=firmware.as_text()>{firmware.version.as_str().to_owned()}</option>
                                        }).collect_view()}
                                        <option value=UNMEASURED_CHOICE>{other}</option>
                                    </select>
                                </label>
                                {move || fw_unmeasured.get().then(|| {
                                    let measured = measured.clone();
                                    let ranges = ranges.clone();
                                    view! {
                                        <label>
                                            "Your firmware version (optional)"
                                            <input
                                                type="text"
                                                inputmode="decimal"
                                                placeholder="for example 1.50"
                                                prop:value=move || fw_typed.get()
                                                on:input=move |event| {
                                                    let text = event_target_value(&event).trim().to_owned();
                                                    let (choice, error) = typed_firmware(
                                                        &text,
                                                        &measured,
                                                        ranges.as_ref().map(|(ranges, epoch)| (ranges, *epoch)),
                                                    );
                                                    fw_typed.set(text);
                                                    fw_choice.set(choice);
                                                    fw_typed_error.set(error);
                                                }
                                            />
                                        </label>
                                        {move || fw_typed_error.get().map(|error| view! { <p class="notice">{error}</p> })}
                                        <p class="muted">"A version we have not measured gets the model measured on this camera's reference firmware, as an experimental result. A version outside the range we have recorded is used the same way."</p>
                                    }
                                })}
                            }.into_any()
                        }}
                    </section>
                    </ui::Stepper>
                    </fieldset>
                }.into_any()
            }
        } }}
        {move || running.get().then(|| view! { <p role="status">"Finding your camera’s closest match…"</p> })}
        {move || error.get().map(|message| if no_supported_probes(&message) {
            view! { <NoSupportedProbes/> }.into_any()
        } else { view! {
            <div class="error" role="alert">
                <strong>"No recipe found for these choices."</strong>
                <p>{message}</p>
                <ul>{blockers.get().into_iter().map(|blocker| view! { <li>{blocker}</li> }).collect_view()}</ul>
                {selected.get().zip(target_version.get()).and_then(|(slug, version)| {
                    looklab_model::file::LookVersion::new(version).ok().map(|version| view! {
                        <TargetCardDownload slug version/>
                    })
                })}
                <p class="field-row">
                    <a href=crate::base::site_url("/contribute")>"Share photos to help build this camera's model"</a>
                    {move || (mode.get() == looklab_publish::SelectionScope::Qualified).then(|| view! {
                        <button class="secondary" on:click=move |_| {
                            mode.set(looklab_publish::SelectionScope::Experimental);
                            run.run(());
                        }>"Try an experimental match"</button>
                    })}
                </p>
            </div>
        }.into_any() })}
        </div>
    }
}

#[component]
fn OutputMethodPicker(
    application: RwSignal<Application>,
    on_change: Callback<Application>,
) -> impl IntoView {
    view! {
        <section aria-label="How to apply the look">
            <h2>"How will you apply it?"</h2>
            <div class="match-methods">
                {[
                    (Application::Camera, "In-camera settings", "A menu-by-menu recipe for your camera."),
                    (Application::Card, "Custom firmware", "A card for firmware that loads looklab looks."),
                    (Application::Software, "Editing app", "An export for an app with a published pipeline."),
                ].into_iter().map(move |(choice, label, detail)| view! {
                    <button
                        type="button"
                        aria-pressed=move || (application.get() == choice).to_string()
                        on:click=move |_| on_change.run(choice)
                    >
                        <strong>{label}</strong>
                        <span>{detail}</span>
                    </button>
                }).collect_view()}
            </div>
        </section>
    }
}

#[component]
fn TargetOutput(
    index: looklab_publish::SiteIndex,
    selected: RwSignal<Option<looklab_model::file::Slug>>,
    scene: RwSignal<Option<Arc<looklab_publish::PreparedScene>>>,
    application: Application,
    requested: Option<looklab_model::file::LookVersion>,
) -> impl IntoView {
    let query = use_query_map();
    let replay = query.get_untracked().get("export").is_some();
    let requested = RwSignal::new(requested);
    let items = index
        .looks
        .iter()
        .filter(|look| look.visibility == looklab_publish::LookVisibility::Public)
        .filter_map(|look| {
            let version = crate::selection::catalog_version(look)?;
            if !version.permits_new_outputs() {
                return None;
            }
            if !(match application {
                Application::Card => version.card_eligible,
                Application::Software => {
                    version.matchable
                        && version.support != looklab_publish::PublishedSupport::EarlyEstimate
                }
                Application::Camera => false,
            }) {
                return None;
            }
            let (scope, blockers) = crate::selection::catalog_scope(look, &index);
            if scope == looklab_publish::SelectionScope::Unassessed {
                return None;
            }
            Some(ui::LookCardItem {
                slug: look.slug.clone(),
                version: version.version.clone(),
                name: look.name.clone(),
                origin: match look.kind {
                    looklab_model::LookKind::NativeFamily => ui::LookOrigin::BuiltIn {
                        cameras: Vec::new(),
                    },
                    looklab_model::LookKind::LutDefined => ui::LookOrigin::Custom {
                        author: "the community".to_owned(),
                    },
                },
                character: String::new(),
                status: version.status,
                scope,
                blockers,
                evidence: None,
                lut: None,
            })
        })
        .collect::<Vec<_>>();
    // An explicit version pin resolves below even when no public item is discoverable.
    if items.is_empty() && requested.get_untracked().is_none() {
        return view! {
            <ui::EmptyState
                title="No card downloads are available yet".to_owned()
                message="Firmware cards are published for the look itself. They do not need a settings model for your camera.".to_owned()
            />
        }.into_any();
    }
    let catalog = StoredValue::new(index);
    view! {
        <section class="match-download">
            <h2>"Which look?"</h2>
            <ui::LookPicker items scene=scene.get() on_select=Callback::new(move |item: ui::LookCardItem| {
                requested.set(None);
                selected.set(Some(item.slug));
            })/>
            {move || {
                let Some(slug) = selected.get() else {
                    return view! { <p>"Choose a target look."</p> }.into_any();
                };
                let target = catalog.with_value(|index| index.looks.iter().find(|look| look.slug == slug).cloned());
                let Some(target) = target else {
                    return ui::failure("This look is not in the published catalog.").into_any();
                };
                let chosen = match requested.get() {
                    Some(version) => target.versions.iter().find(|entry| entry.version == version),
                    None => crate::selection::catalog_version(&target),
                };
                let Some(version) = chosen else {
                    return ui::failure("That version of this look is not published.").into_any();
                };
                let (scope, blockers) = catalog.with_value(|index| {
                    crate::selection::catalog_version_scope(&target, &version.version, index)
                });
                if scope == looklab_publish::SelectionScope::Unassessed
                    && !(application == Application::Software
                        && replay
                        && requested.get().is_some())
                {
                    return ui::failure(
                        blockers.first().map(String::as_str).unwrap_or(
                            "This version has not been checked for these settings.",
                        ),
                    )
                    .into_any();
                }
                if application == Application::Software
                    && version.support == looklab_publish::PublishedSupport::EarlyEstimate
                {
                    return ui::failure(
                        "This version is an experimental early estimate, and export validation needs a supported probe. There is no editing-app export for it.",
                    )
                    .into_any();
                }
                match application {
                    Application::Card => view! {
                        <h3>{target.name.clone()}</h3>
                        <p>"Your firmware translates this look for its own pipeline. No camera settings model or matching result is needed."</p>
                        <TargetCardDownload slug version=version.version.clone()/>
                    }.into_any(),
                    Application::Software => view! {
                        <super::software_export::SoftwareExportPanel
                            index=catalog.get_value() slug version=version.version.clone()
                        />
                    }.into_any(),
                    Application::Camera => ().into_any(),
                }
            }}
        </section>
    }.into_any()
}

#[component]
fn MatchResult(
    reply: MatchReply,
    inputs: MatchInputs,
    #[prop(default = Application::Camera)] application: Application,
    #[prop(default = looklab_publish::SelectionScope::Unassessed)]
    scope: looklab_publish::SelectionScope,
    #[prop(default = Vec::new())] blockers: Vec<String>,
    #[prop(default = looklab_publish::CameraModelProvenance::Unknown)]
    camera_model_provenance: looklab_publish::CameraModelProvenance,
) -> impl IntoView {
    let preview =
        RwSignal::new(Load::<(Arc<Vec<u8>>, Arc<looklab_publish::PreparedScene>)>::Loading);
    let slug = reply.target_slug.to_string();
    let version = reply.target_version.to_string();
    let body_id = reply.body.clone();
    let body = RwSignal::new(None::<looklab_publish::BodyPage>);
    let heading = RwSignal::new("Your camera recipe".to_owned());
    let evidence = RwSignal::new(None::<String>);
    let full_preview_error = RwSignal::new(None::<String>);
    let full_scene = RwSignal::new(None::<Arc<looklab_publish::PreparedScene>>);
    let camera_id = body_id.clone();
    let result_epoch = reply.epoch;
    let newer_experimental = RwSignal::new(false);
    if scope == looklab_publish::SelectionScope::Qualified
        && let Some(selection) = reply.selection.clone()
    {
        let body = body_id.clone();
        let sim = reply.card.sim.clone();
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            let newer = match_data::newer_experimental_fit(&body, result_epoch, &sim, &selection)
                .await
                .unwrap_or(false);
            newer_experimental.set(newer);
        });
    }
    leptos::task::spawn_local_scoped_with_cancellation(async move {
        if let Ok(mut camera) = camera_page(&camera_id).await {
            camera.epochs.retain(|epoch| epoch.id == result_epoch);
            body.set(Some(camera));
        }
    });
    Effect::new(move |_| {
        let slug = slug.clone();
        let version = version.clone();
        let body_id = body_id.clone();
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            let result = async {
                let index = data::index().await?;
                let wanted = data::wanted_optional().await;
                evidence.set(
                    wanted
                        .as_ref()
                        .and_then(|wanted| data::missing_captures(wanted, &index, &slug)),
                );
                let look_name = index
                    .looks
                    .iter()
                    .find(|look| look.slug.as_str() == slug)
                    .map(|look| look.name.as_str())
                    .unwrap_or("This look");
                let camera = index
                    .bodies
                    .iter()
                    .find(|camera| camera.id == body_id)
                    .map(|camera| format!("{} {}", camera.make, camera.model))
                    .unwrap_or_else(|| "camera".to_owned());
                heading.set(format!("{look_name} on your {camera}"));
                let scene = index
                    .scenes
                    .iter()
                    .find(|scene| scene.kind == looklab_publish::SceneKind::Photo)
                    .ok_or("No sample photos are published.")?;
                let target = data::preview(&slug, &version).await?;
                let thumbnail = data::scene_thumbnail(scene.name.as_str()).await?;
                preview.set(Load::Ready((target, Arc::new(thumbnail))));
                let _ = JsFuture::from(preview_paint()).await;
                match data::scene(scene.name.as_str()).await {
                    Ok(full) => full_scene.set(Some(Arc::new(full))),
                    Err(error) => full_preview_error.set(Some(error)),
                }
                Ok::<_, String>(())
            }
            .await;
            if let Err(error) = result {
                preview.set(Load::Failed(error));
            }
        });
    });
    let predicted = Arc::new(reply.realization_lut);
    let permalink = reply.permalink.clone();
    let href = crate::base::site_url(&format!(
        "/match/r/{}{}",
        encode_base64url(permalink.as_bytes()),
        match application {
            Application::Camera => "",
            Application::Card => "?apply=card",
            Application::Software => "?apply=software",
        }
    ));
    let message = RwSignal::new(None::<String>);
    let card_error = RwSignal::new(None::<String>);
    let settings = reply
        .results
        .first()
        .map(|best| best.settings.clone())
        .unwrap_or_default();
    let copy_settings = settings.clone();
    let copy_card = reply.card.clone();
    let save = pin_recipe(&permalink, &settings);
    let card = reply.card.clone();
    let card_experimental = reply.card.experimental;
    let export_slug = reply.target_slug.to_string();
    let export_version = reply.target_version.to_string();
    let software_href = crate::base::site_url(&format!(
        "/match?apply=software&look={}&version={}",
        crate::base::query_component(reply.target_slug.as_str()),
        crate::base::query_component(reply.target_version.as_str())
    ));
    let excluded = excluded_note(&reply.excluded);
    let firmware_line = firmware_note(reply.firmware.as_ref());
    let copy_firmware_line = firmware_line.clone();
    let session = crate::session::use_session();
    let copy = move |_| {
        let mut text = recipe_text(&copy_card, body.get_untracked().as_ref(), &copy_settings);
        if let Some(line) = &copy_firmware_line {
            text.push_str(line);
            text.push('\n');
        }
        spawn_local(async move {
            let result = match JsFuture::from(copy_recipe(&text)).await {
                Ok(_) => "Settings copied. Paste them into your notes.".to_owned(),
                Err(_) => {
                    "Could not access the clipboard. Select the settings card above to copy it."
                        .to_owned()
                }
            };
            message.set(Some(result));
        });
    };
    let save_profile = move |_| {
        let save = save.clone();
        spawn_local(async move {
            let saved = match save {
                Ok(text) => save_recipe(session, &text).await,
                Err(error) => Err(error),
            };
            message.set(Some(match saved {
                Ok(()) => "Saved to your profile on this device.".to_owned(),
                Err(error) => error,
            }));
        });
    };
    let card_name = crate::files::card_filename(&export_slug);
    let card_button_name = card_name.clone();
    let download_card = move |_| {
        let slug = export_slug.clone();
        let version = export_version.clone();
        let card_name = card_name.clone();
        spawn_local(async move {
            let result = data::card(&slug, &version, data::CardUse::Download)
                .await
                .and_then(|bytes| {
                    crate::files::download(&card_name, &bytes, "application/octet-stream")
                });
            card_error.set(result.err());
        });
    };
    view! {
        <section class="match-result">
            <h2>{move || heading.get()}</h2>
            {move || view! { <ui::StatusMarks scope evidence=evidence.get() labelled=true/> }}
            <p class="muted">{format!("Scoring metric: {}.", reply.card.metric.identity())}</p>
            {excluded.map(|note| view! { <p class="muted">{note}</p> })}
            {blockers.into_iter().map(|blocker| view! { <p class="notice">{blocker}</p> }).collect_view()}
            {firmware_line.map(|line| view! { <p class="notice">{line}</p> })}
            {(camera_model_provenance == looklab_publish::CameraModelProvenance::Synthetic).then(|| view! {
                <ui::Notice message="Sample data: these settings use a simulated camera model, not measured camera response. Do not treat this demonstration as a tested recipe.".to_owned()/>
            })}
            <ui::Disclosure summary="Details".to_owned()>
                {reply.selection.as_ref().map(|selection| view! {
                    <p>{format!(
                        "Selection: {} · bundle {} · {} pinned reports",
                        selection.mode.as_str(),
                        selection.bundle.to_hex(),
                        selection.reports.len()
                    )}</p>
                })}
                {reply.firmware.as_ref().map(|serving| view! {
                    <p>{firmware_detail(serving)}</p>
                })}
            </ui::Disclosure>
            {move || match preview.get() {
                Load::Loading => ui::loading().into_any(),
                Load::Failed(error) => view! { <PreviewFailure error/> }.into_any(),
                Load::Ready((target, scene)) => view! {
                    <ui::Viewer
                        lut_a=Signal::derive(move || target.clone())
                        lut_b=Signal::derive({
                            let predicted = predicted.clone();
                            move || predicted.clone()
                        })
                        scene=Signal::derive(move || full_scene.get().unwrap_or_else(|| scene.clone()))
                        label_a="Target look".to_owned()
                        label_b="Your camera at these settings".to_owned()
                    />
                    <div class="match-preview-labels">
                        <span>"Left: target look"</span>
                        <span>"Right: your camera at these settings"</span>
                    </div>
                }.into_any(),
            }}
            {move || full_preview_error.get().map(|error| view! {
                <p role="status">"Showing the smaller preview. The full-size photo could not load."</p>
                <ui::Disclosure summary="Preview details".to_owned()>
                    <p>{error}</p>
                </ui::Disclosure>
            })}
            <Card card=card body=body settings=settings newer_experimental=newer_experimental/>
            <div class="match-actions">
                <button on:click=copy>"Copy as text"</button>
                <a class="button secondary" href=href>"Share link"</a>
                <button class="secondary" on:click=save_profile>"Save to my profile"</button>
            </div>
            {move || message.get().map(|message| view! { <p role="status">{message}</p> })}
            {(application == Application::Card).then(|| view! {
                <section class="match-download">
                    <h3>"Card file"</h3>
                    <p>"This is the look's card, not a result for one camera. It does not use this camera's settings model. Firmware translates it, and that translation is not checked here."</p>
                    {card_experimental.map(|images| view! {
                        <p class="notice" role="note">
                            {format!(
                                "This card is experimental: the target rests on {} {} and no region has been checked against independent photos yet. ",
                                images.get(),
                                if images.get() == 1 { "image" } else { "images" }
                            )}
                            <a href=crate::base::site_url("/contribute/wanted")>"Help with a few more shots →"</a>
                        </p>
                        <p class="muted">"More independent photos, from different scenes, help check this look."</p>
                    })}
                    <p>"Use firmware that supports looklab cards. Copy this file to your card’s look folder, then choose it in the firmware’s look menu."</p>
                    <a href=crate::base::site_url("/developers")>
                        "Compatible firmware and installation help"
                    </a>
                    <p class="muted">{format!("File name: {card_button_name}")}</p>
                    <button on:click=download_card>{format!("Download {card_button_name}")}</button>
                    {move || card_error.get().map(|error| view! {
                        <p role="alert">{error}</p>
                    })}
                </section>
            })}
            {(application == Application::Software && card_experimental.is_none()).then(|| view! {
                <section class="match-download">
                    <h3>"Editing-app export"</h3>
                    <p>"Choose a published pipeline to build and validate an export for this target version."</p>
                    <a class="button" href=software_href>"Choose an editing-app pipeline"</a>
                </section>
            })}
            <InlineVerification inputs=inputs.clone()/>
        </section>
    }
}

fn menu_name(key: &str) -> String {
    match key {
        "highlight" | "highlight_tone" => "Highlight tone",
        "shadow" | "shadow_tone" => "Shadow tone",
        "color" => "Color",
        "sharpness" => "Sharpness",
        "noise_reduction" => "Noise reduction",
        "wb_r" | "wb_shift_r" => "White balance shift: red",
        "wb_b" | "wb_shift_b" => "White balance shift: blue",
        "exposure_compensation" => "Exposure compensation",
        "dr" | "dynamic_range" => "Dynamic range",
        "color_chrome_effect" => "Color Chrome Effect",
        "color_chrome_fx_blue" => "Color Chrome FX Blue",
        "grain" => "Grain effect",
        "clarity" => "Clarity",
        _ => return key.replace('_', " "),
    }
    .to_owned()
}

fn score_uncertainty_text(card: &looklab_wasm::dto::CardDto) -> String {
    format!(
        "{} {}",
        setting_adjustment_uncertainty_text(card.sigma_band, Some(card.response_band_basis)),
        OVERALL_MATCH_UNCERTAINTY_UNMEASURED,
    )
}

fn recipe_text(
    card: &looklab_wasm::dto::CardDto,
    body: Option<&looklab_publish::BodyPage>,
    settings: &looklab_model::realization::Settings,
) -> String {
    let mut text = format!(
        "looklab settings\nFilm simulation: {}\nScoring metric: {}\n",
        data::sim_name(&card.sim),
        card.metric.identity()
    );
    match card.output {
        Some(context) => text.push_str(&format!(
            "Camera output encoding: {}\n",
            context.camera.encoding.as_str()
        )),
        None => text.push_str("Historical pre-clip recipe: no output encoding recorded.\n"),
    }
    if let Some(base) = &card.approximated_base {
        text.push_str(&format!(
            "Approximation: the target's fitted coefficients approximate the declared base {base}.\n"
        ));
    }
    if let Some(scope) = &card.destination_scope {
        text.push_str(&format!("Destination realization: {scope}.\n"));
    }
    text.push_str(&format!(
        "Reachability: {}\n",
        reachability_text(&card.reachability)
    ));
    text.push_str(&format!(
        "Predicted median ΔE {:.2}; p95 {:.2}.\n{}\nIndependently assessed: {} of {} declared points.\n",
        card.median_delta_e,
        card.p95_delta_e,
        score_uncertainty_text(card),
        card.reachability.assessed,
        card.reachability.declared,
    ));
    text.push_str(&format!("Camera discrepancy: {}.\n", card.weight_basis));
    text.push_str(joint_uncertainty_text(card.joint_uncertainty));
    text.push('\n');
    if let Some(images) = card.experimental {
        text.push_str(&format!(
            "Support: an experimental estimate from {} {}; no region has been checked against independent photos.\n",
            images.get(),
            if images.get() == 1 { "image" } else { "images" }
        ));
        text.push_str(EXPERIMENTAL_UNCERTAINTY_NOTE);
        text.push('\n');
    }
    for entry in &card.entries {
        text.push_str(&format!(
            "{}: {}",
            menu_name(entry.key.as_str()),
            menu_entry_value(entry, body, settings)
        ));
        if matches!(
            entry.coverage,
            looklab_match::ControlCoverage::PriorDriven
                | looklab_match::ControlCoverage::RecipeOnly
        ) && let Some(label) = entry.coverage.label()
        {
            text.push_str(&format!(", {label}"));
        }
        text.push('\n');
    }
    if let Some(note) = &card.exposure_note {
        text.push_str(note);
        text.push('\n');
    }
    for line in equivalent_lines(card) {
        text.push_str(&format!("Equally close: {line}\n"));
    }
    text
}

fn equivalent_lines(card: &looklab_wasm::dto::CardDto) -> Vec<String> {
    card.equivalent
        .iter()
        .map(|alternative| {
            let mut parts: Vec<String> = Vec::new();
            if alternative.sim != card.sim {
                parts.push(format!(
                    "Film simulation {}",
                    data::sim_name(&alternative.sim)
                ));
            }
            parts.extend(
                alternative
                    .changes
                    .iter()
                    .map(|change| format!("{} {}", menu_name(change.key.as_str()), change.value)),
            );
            parts.join(", ")
        })
        .collect()
}

/// What the σ an experimental selection reads does not contain (docs/02 §5, experimental probe
/// rule).
const EXPERIMENTAL_UNCERTAINTY_NOTE: &str =
    "The uncertainty used to pick these regions does not include any check against unseen photos.";

#[component]
pub fn Card(
    card: looklab_wasm::dto::CardDto,
    #[prop(optional)] body: Option<RwSignal<Option<looklab_publish::BodyPage>>>,
    #[prop(default = looklab_model::realization::Settings::new())]
    settings: looklab_model::realization::Settings,
    #[prop(optional)] newer_experimental: Option<RwSignal<bool>>,
) -> impl IntoView {
    let estimate = ui::ClosenessEstimate::point(
        card.median_delta_e,
        card.p95_delta_e.max(card.median_delta_e),
        if card.confidence == looklab_wasm::dto::ConfidenceDto::Low || card.experimental.is_some() {
            ui::EstimateConfidence::EarlyEstimate
        } else {
            ui::EstimateConfidence::Established
        },
    );
    let entries = card.entries.clone();
    let settings = StoredValue::new(settings);
    let exposure = card
        .entries
        .iter()
        .find(|entry| entry.key.as_str() == "exposure_compensation" && entry.changed)
        .cloned();
    let mut regions = card
        .missed
        .iter()
        .filter(|region| {
            ui::DeltaE::new(region.remaining_delta_e)
                .map(ui::closeness_level)
                .is_some_and(|level| level >= ui::ClosenessLevel::Close)
        })
        .map(|region| region_name(&region.region))
        .collect::<Vec<_>>();
    regions.sort_unstable();
    regions.dedup();
    let regions_text = if card.reachability.assessed == 0 {
        "No regions have been checked, so the rendered evaluation is descriptive only.".to_owned()
    } else if regions.is_empty() {
        "Nothing noticeable is predicted to differ.".to_owned()
    } else {
        format!("Differences may remain in {}.", regions.join(", "))
    };
    let reachability = reachability_text(&card.reachability);
    let metric = card.metric.identity();
    let uncertainty_text = score_uncertainty_text(&card);
    let score_detail = uncertainty_text.clone();
    let output = match card.output {
        Some(context) => format!(
            "Target {} at clip {:.3}; camera {} at clip {:.3}.",
            context.target.encoding.as_str(),
            context.target.clip_k,
            context.camera.encoding.as_str(),
            context.camera.clip_k
        ),
        None => "Historical pre-clip metric; no output context was recorded.".to_owned(),
    };
    let equivalent = equivalent_lines(&card);
    let equivalent_detail = (!card.equivalent.is_empty()).then(|| {
        let medians: Vec<String> = card
            .equivalent
            .iter()
            .map(|alternative| format!("{:.2}", alternative.median_delta_e))
            .collect();
        format!(
            "Equally close settings predict a median ΔE within {:.1} of this recipe's: {}.",
            looklab_match::EQUIVALENCE_TOLERANCE_DE,
            medians.join(", ")
        )
    });
    view! {
        <article class="recipe-card">
            <header>
                <p class="eyebrow">"Your settings"</p>
                <p class="muted">{match card.output {
                    Some(context) => format!("Camera output encoding: {}.", context.camera.encoding.as_str()),
                    None => "Historical pre-clip recipe: no camera output encoding was recorded.".to_owned(),
                }}</p>
                <h3>"Take this recipe shooting"</h3>
                {estimate.map(|estimate| view! { <ui::Closeness estimate additional_detail=score_detail/> })}
                {card.experimental.map(|images| view! {
                    <p class="notice" role="note">
                        {format!(
                            "This estimate rests on {} {} and no region has been checked against independent photos. ",
                            images.get(),
                            if images.get() == 1 { "image" } else { "images" }
                        )}
                        <a href=crate::base::site_url("/contribute/wanted")>"Help with a few more shots →"</a>
                    </p>
                })}
            </header>
            <dl class="recipe-settings">
                <dt>"Film simulation"</dt>
                <dd>{data::sim_name(&card.sim)}</dd>
                {move || {
                    let mut entries = entries.clone();
                    let camera = body.and_then(|body| body.get());
                    if let Some(epoch) = camera.as_ref().and_then(|camera| camera.epochs.first()) {
                        entries.sort_by_key(|entry| {
                            epoch.controls.iter().position(|control| control.key == entry.key)
                                .unwrap_or(usize::MAX)
                        });
                    }
                    entries.into_iter().map(|entry| {
                        let value = settings.with_value(|settings| {
                            menu_entry_value(&entry, camera.as_ref(), settings)
                        });
                        view! {
                            <dt>{menu_name(entry.key.as_str())}</dt>
                            <dd>{value}{entry.coverage.label().map(|label| view! { " " <span class="badge muted">{label}</span> })}{entry.response_covariance_absence.map(|absence| view! { " " <span class="badge muted">{absence.setting_effect_label()}</span> })}</dd>
                        }
                    }).collect_view()
                }}
            </dl>
            {move || body.and_then(|body| body.get()).and_then(|camera| {
                exposure.as_ref().map(|entry| {
                    let value = settings.with_value(|settings| {
                        menu_entry_value(entry, Some(&camera), settings)
                    });
                    view! {
                        <p>
                            {format!("Use {value} {} on your {} to help match brightness.",
                                menu_name(entry.key.as_str()).to_lowercase(), camera.model)}
                        </p>
                    }
                })
            })}
            {card.exposure_note.map(|note| view! { <p>{note}</p> })}
            <h4>"What won’t match exactly"</h4>
            <p>{reachability}</p>
            <p>"Lighting and scene colors can change the match. The split preview shows the differences predicted at these settings."</p>
            <p>{regions_text}</p>
            {(!equivalent.is_empty()).then(|| view! {
                <h4>"Equally close settings"</h4>
                <p>"These settings are predicted to match just as closely. The checks can't tell them apart from the recipe above."</p>
                <ul>{equivalent.into_iter().map(|line| view! { <li>{line}</li> }).collect_view()}</ul>
            })}
            <p class="muted">{match card.confidence {
                looklab_wasm::dto::ConfidenceDto::High => "The model has stronger support for these settings.",
                looklab_wasm::dto::ConfidenceDto::Medium => "This is an estimate. Check a few of your own shots.",
                looklab_wasm::dto::ConfidenceDto::Low => "Early estimate. More shared photos would improve this recipe.",
            }}</p>
            <ui::Disclosure summary="Details".to_owned()>
                <p>{format!("Scoring metric: {metric}.")}</p>
                <p>{output}</p>
                <p>{format!("Predicted median ΔE {:.2}; p95 {:.2}.", card.median_delta_e, card.p95_delta_e)}</p>
                <p>{uncertainty_text}</p>
                <p>{format!("Independently assessed: {} of {} declared points.", card.reachability.assessed, card.reachability.declared)}</p>
                {card.experimental.map(|_| view! { <p>{EXPERIMENTAL_UNCERTAINTY_NOTE}</p> })}
                <p>{format!("Camera discrepancy: {}.", card.weight_basis)}</p>
                <p>{joint_uncertainty_text(card.joint_uncertainty)}</p>
                <p>{card.residual_summary}</p>
                {equivalent_detail.map(|detail| view! { <p>{detail}</p> })}
                <p>{card.confidence_reason}</p>
                {move || newer_experimental.is_some_and(|newer| newer.get()).then(|| view! {
                    <p>"A newer experimental fit is available. This recommendation uses the latest qualified fit."</p>
                })}
            </ui::Disclosure>
        </article>
    }
}

#[component]
pub fn MatchResultPage() -> impl IntoView {
    let params = use_params_map();
    let query = use_query_map();
    let application =
        Memo::new(move |_| Application::from_query(query.get().get("apply").as_deref()));
    let state = RwSignal::new(
        Load::<(
            MatchReply,
            MatchInputs,
            looklab_publish::SelectionScope,
            Vec<String>,
            looklab_publish::CameraModelProvenance,
        )>::Loading,
    );
    let pending_target = RwSignal::new(None::<(Arc<Vec<u8>>, Arc<looklab_publish::PreparedScene>)>);
    let generation = RwSignal::new(0_u32);
    Effect::new(move |_| {
        let raw = params.get().get("permalink").unwrap_or_default();
        let mine = generation.get_untracked().wrapping_add(1);
        generation.set(mine);
        state.set(Load::Loading);
        pending_target.set(None);
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            let result = async {
                let bytes = crate::webauthn::decode_base64url(&raw)
                    .ok_or("This share link is incomplete. Create a new recipe.")?;
                let text =
                    String::from_utf8(bytes).map_err(|_| "This share link is not readable.")?;
                let pinned = Permalink::parse(&text).map_err(|error| error.to_string())?;
                let replay =
                    pinned.recipe.is_some() || query.get().get("replay").as_deref() == Some("1");
                let scoped = if replay {
                    match_data::replay_inputs_from_permalink(&pinned).await?
                } else {
                    match_data::inputs_from_permalink(&pinned).await?
                };
                let target_slug = pinned.target_slug.clone();
                let target_version = scoped.target_version.to_string();
                spawn_local(async move {
                    let photo = async {
                        let index = data::index().await?;
                        let scene = index
                            .scenes
                            .iter()
                            .find(|scene| scene.kind == looklab_publish::SceneKind::Photo)
                            .or_else(|| index.scenes.first())
                            .ok_or("No sample photos are available.")?;
                        let lut = data::preview(&target_slug, &target_version).await?;
                        let photo = data::scene_thumbnail(scene.name.as_str()).await?;
                        Ok::<_, String>((lut, Arc::new(photo)))
                    }
                    .await;
                    if generation.try_get_untracked() == Some(mine)
                        && let Ok(photo) = photo
                    {
                        let _ = pending_target.try_set(Some(photo));
                    }
                });
                let reply = match_worker(&scoped.inputs).await?;
                if reply.target_slug.as_str() != pinned.target_slug.as_str()
                    || reply.target_version != scoped.target_version
                {
                    return Err(
                        "The accepted target changed while this recipe loaded. Reload to try again."
                            .into(),
                    );
                }
                let notice = replay_notice(&pinned, replay, &reply.permalink)?;
                let mut blockers = scoped.blockers;
                if replay {
                    blockers.insert(
                        0,
                        notice
                            .unwrap_or("This replays the saved calculation as it was recorded.")
                            .to_owned(),
                    );
                }
                Ok((
                    reply,
                    scoped.inputs,
                    scoped.scope,
                    blockers,
                    scoped.camera_model_provenance,
                ))
            }
            .await;
            state.set(match result {
                Ok(reply) => Load::Ready(reply),
                Err(error) => Load::Failed(error),
            });
        });
    });
    view! {
        <div class="match-page">
            <h1>"Your camera recipe"</h1>
            {move || match state.get() {
                Load::Loading => view! {
                    <p role="status">"Calculating your camera settings…"</p>
                    {move || pending_target.get().map(|(lut, scene)| view! {
                        <ui::Viewer lut_a=Signal::stored(lut) scene=Signal::stored(scene) label_a="Target look".to_owned()/>
                        <p>"Target look. Your camera’s result will appear when the calculation finishes."</p>
                    })}
                }.into_any(),
                Load::Failed(error) if no_supported_probes(&error) => view! {
                    <NoSupportedProbes/>
                }.into_any(),
                Load::Failed(error) => view! {
                    <div class="error" role="alert">
                        <strong>"This recipe could not be replayed."</strong>
                        <p>{error}</p>
                    </div>
                }.into_any(),
                Load::Ready((reply, inputs, scope, blockers, camera_model_provenance)) => view! {
                    <MatchResult reply inputs=inputs application=application.get() scope=scope blockers=blockers camera_model_provenance=camera_model_provenance/>
                }.into_any(),
            }}
        </div>
    }
}

#[component]
fn NoSupportedProbes() -> impl IntoView {
    view! {
        <div role="status">
            <p>"This Look does not yet have enough reliable colour measurements to recommend settings."</p>
            <p class="field-row">
                <a href=crate::base::site_url("/contribute")>"Share photos to help check this Look"</a>
            </p>
        </div>
    }
}

fn no_supported_probes(message: &str) -> bool {
    message
        == looklab_wasm::FacadeError::Match(looklab_match::MatchError::NoSupportedProbes)
            .to_string()
}

async fn match_worker(inputs: &MatchInputs) -> Result<MatchReply, String> {
    let request = encode_match_request(&looklab_wasm::MatchRequest {
        inputs: inputs.clone(),
    });
    let worker = MatchWorker::spawn()?;
    let reply = worker
        .run_match(&request)
        .await
        .map_err(|failure| failure.0)?;
    decode_match_reply(&reply)
}

#[component]
fn InlineVerification(inputs: MatchInputs) -> impl IntoView {
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let outcome = RwSignal::new(None::<looklab_wasm::VerifyReply>);
    let inputs = StoredValue::new(inputs);
    let receive = Callback::new(move |files: Vec<web_sys::File>| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let result = async {
                let local = crate::files::selected_files(files);
                if !local.iter().any(crate::files::LocalFile::is_jpeg) { return Err("Choose JPEGs shot at these settings, together with their original RAW files.".to_owned()); }
                let scanned = crate::files::scan_metadata(&local, |_, _| {}).await?;
                let pairing = looklab_wasm::inspect_metadata(&scanned).map_err(|error| error.to_string())?;
                if pairing.groups.is_empty() { return Err("Add the original RAW files alongside these JPEGs so their colors can be measured.".into()); }
                let (groups, _, failures) = crate::pages::contribute::run_files(&pairing, &local, crate::worker::default_worker_count()).await?;
                if groups.is_empty() { return Err(failures.first().map(|failure| failure.message.clone()).unwrap_or_else(|| "Add the original RAW files alongside these JPEGs so their colors can be measured.".into())); }
                let inputs = inputs.get_value();
                let mut observed_blobs = Vec::new();
                for blob in groups.iter().flat_map(|group| &group.blobs) {
                    observed_blobs.push(blob.bytes().await?);
                }
                let request = looklab_wasm::encode_verify_request(&looklab_wasm::VerifyRequestMessage { inputs, observed_blobs });
                let worker = MatchWorker::spawn()?;
                let bytes = worker.run_verify(&request).await.map_err(|failure| failure.0)?;
                looklab_wasm::decode_verify_reply(&bytes)
            }.await;
            match result {
                Ok(reply) => outcome.set(Some(reply)),
                Err(message) => error.set(Some(message)),
            }
            busy.set(false);
        });
    });
    view! {
        <section class="match-verification">
            <ui::Disclosure summary="Check with your shots".to_owned()>
                <h3>"How close is your camera?"</h3>
                <p>"Shoot two to four photos at these settings. Drop the JPEGs and their original RAW files here to measure the match and get an improved suggestion. Your photos stay on this device."</p>
                <ui::DropZone
                    on_files=receive
                    accept=crate::files::camera_originals_accept_attribute()
                    folders=false
                    prompt="Drop your JPEGs and original RAW files here. Nothing is uploaded.".to_owned()
                    disabled=busy
                />
        {move || busy.get().then(|| view! { <p role="status">"Checking your photos on this device…"</p> })}
        {move || error.get().map(|message| view! { <p role="alert">{message}</p> })}
        {move || outcome.get().map(|reply| {
            let measured = ui::DeltaE::new(reply.first_measured.median).map(ui::closeness_level).map(|level| level.label()).unwrap_or("Not enough measurements");
            let status = match reply.first_measured.status {
                AssessmentStatus::Assessed => {
                    "Joint conditional-mean uncertainty is assessed for these captured colours."
                }
                AssessmentStatus::Partial => {
                    "Partial assessment: some declared settings or contributor cells are assessed; significance is not complete."
                }
                AssessmentStatus::Unassessed => {
                    "Descriptive only: uncertainty and significance are not checked for these captured colours."
                }
            };
            let metric = reply.first_measured.metric.identity();
            let prediction_adjustment = setting_adjustment_uncertainty_text(
                reply.first.sigma_band,
                reply.first.response_covariance_absence.is_some().then_some(ResponseBandBasis::PriorBeforeEvidence),
            );
            let output = match reply.first.output {
                Some(context) => format!(
                    "Camera output encoding: {}.",
                    context.camera.encoding.as_str()
                ),
                None => "Historical pre-clip measurement: no output encoding was recorded.".to_owned(),
            };
            view! {
                <h3>"Your measured colours"</h3>
                <p>{format!("{measured}, based on your photos. {status}")}</p>
                <ui::Disclosure summary="Measurement details".to_owned()>
                    <p>{format!("Scoring metric: {metric}.")}</p>
                    <p>{output}</p>
                    <p>{format!(
                        "Measured median ΔE {:.2}, p95 {:.2}, from {} color samples. The original predicted median was {:.2}. These photos may not cover every color or lighting condition.",
                        reply.first_measured.median,
                        reply.first_measured.p95,
                        reply.first_measured.count,
                        reply.first.median_delta_e,
                    )}</p>
                    <p>{prediction_adjustment} " " {OVERALL_MATCH_UNCERTAINTY_UNMEASURED}</p>
                </ui::Disclosure>
                <Card card=reply.card settings=reply.second.settings/>
            }
        })}
            </ui::Disclosure>
        </section>
    }
}

const RERUN_NOTICE: &str = "This saved recipe was computed by an earlier search and could not be reproduced exactly; showing the current result.";

/// A query link reruns silently; a link with recorded settings must reproduce exactly.
fn replay_notice(
    pinned: &Permalink,
    replay: bool,
    recomputed: &str,
) -> Result<Option<&'static str>, String> {
    if !replay || recomputed == pinned.canonical() {
        return Ok(None);
    }
    if pinned.recipe.is_some() {
        return Err("The saved versions no longer reproduce this recipe.".into());
    }
    Ok(Some(RERUN_NOTICE))
}

/// `permalink` with `settings` recorded, so replaying it shows them without searching.
fn pin_recipe(
    permalink: &str,
    settings: &looklab_model::realization::Settings,
) -> Result<String, String> {
    let mut pinned = Permalink::parse(permalink).map_err(|error| error.to_string())?;
    pinned.recipe = Some(settings.clone());
    Ok(pinned.canonical())
}

async fn save_recipe(session: crate::session::SessionContext, text: &str) -> Result<(), String> {
    let pinned = Permalink::parse(text).map_err(|error| error.to_string())?;
    session
        .require_profile()
        .await
        .ok_or("Sign in to save this recipe.")?;
    let profile = crate::idb::get(crate::idb::StorageKey::CREDENTIAL)
        .await?
        .ok_or("Sign in again to save this recipe on this device.")?;
    let stored =
        read_recipes(&profile).map_err(|_| "Your browser could not read saved recipes.")?;
    let mut recipes: Vec<String> =
        serde_json::from_str(&stored).map_err(|_| "Saved recipes could not be read.")?;
    let canonical = pinned.canonical();
    if !recipes.contains(&canonical) {
        recipes.push(canonical);
    }
    let text = serde_json::to_string(&recipes).map_err(|error| error.to_string())?;
    write_recipes(&profile, &text).map_err(|_| "Your browser could not save this recipe.".into())
}

#[component]
pub fn SavedRecipes() -> impl IntoView {
    let recipes = RwSignal::new(Vec::<Permalink>::new());
    let session = crate::session::use_session();
    Effect::new(move |_| {
        let _ = session.state.get();
        recipes.set(Vec::new());
        spawn_local(async move {
            if let Ok(Some(profile)) = crate::idb::get(crate::idb::StorageKey::CREDENTIAL).await
                && let Ok(text) = read_recipes(&profile)
                && let Ok(saved) = serde_json::from_str::<Vec<String>>(&text)
            {
                recipes.set(
                    saved
                        .iter()
                        .filter_map(|text| Permalink::parse(text).ok())
                        .collect(),
                );
            }
        });
    });
    view! {
        <section>
            <h2>"Saved recipes"</h2>
            <p class="muted">"Saved for your profile in this browser. Keep a share link to open a recipe on another device."</p>
            {move || if recipes.get().is_empty() {
                view! {
                    <p>"No saved recipes yet. Get a look for your camera, then choose Save to my profile."</p>
                    <a href=crate::base::site_url("/match")>"Get the look"</a>
                }.into_any()
            } else {
                view! {
                    <ul>
                        {recipes.get().into_iter().map(|recipe| view! {
                            <li>
                                <a href=crate::base::site_url(&format!("/match/r/{}?replay=1",
                                    encode_base64url(recipe.canonical().as_bytes())))>
                                    {format!("{} on {}", recipe.target_slug, recipe.body)}
                                </a>
                            </li>
                        }).collect_view()}
                    </ul>
                }.into_any()
            }}
        </section>
    }
}

async fn camera_page(id: &BodyId) -> Result<looklab_publish::BodyPage, String> {
    let (make, model) = id
        .as_str()
        .split_once('/')
        .ok_or("This camera address is incomplete.")?;
    data::body(make, model).await
}

/// The `<select>` value of "another version in the range, not measured".
const UNMEASURED_CHOICE: &str = "unmeasured";

/// The typed version for the "not measured" choice: `None` without an error when empty
/// (docs/04 §2). `measured` is never empty; its first entry gives the body and epoch. A version
/// that resolves to another of the camera's epochs belongs to that range's model.
fn typed_firmware(
    text: &str,
    measured: &[looklab_schema::FirmwareId],
    ranges: Option<(&looklab_schema::EpochRanges, u32)>,
) -> (Option<looklab_schema::FirmwareId>, Option<String>) {
    if text.is_empty() {
        return (None, None);
    }
    let Ok(version) = text.parse::<looklab_schema::FirmwareVersion>() else {
        return (
            None,
            Some(format!("{text} is not a firmware version such as 1.50.")),
        );
    };
    if let Some((ranges, epoch)) = ranges
        && let Some((resolved, _)) = ranges.resolve(&version)
        && resolved != epoch
        && let Some(range) = ranges.range(resolved)
    {
        return (
            None,
            Some(format!(
                "{text} belongs to this camera's firmware range {}–{}; choose that range above.",
                range.from.as_str(),
                range.to.as_str()
            )),
        );
    }
    let Some(template) = measured.first() else {
        return (None, None);
    };
    let firmware = looklab_schema::FirmwareId {
        body: template.body.clone(),
        epoch: template.epoch,
        version,
    };
    if measured.contains(&firmware) {
        return (
            None,
            Some(format!(
                "Firmware {text} is measured; choose it in the list."
            )),
        );
    }
    (Some(firmware), None)
}

/// Whether the requested version lies outside the epoch's declared range (docs/03, epoch map).
fn outside_recorded_range(serving: &looklab_wasm::dto::FirmwareServingDto) -> bool {
    let (Some(requested), Ok(from), Ok(to)) = (
        serving.requested.as_ref(),
        serving
            .range_from
            .parse::<looklab_schema::FirmwareVersion>(),
        serving.range_to.parse::<looklab_schema::FirmwareVersion>(),
    ) else {
        return false;
    };
    !(looklab_schema::FirmwareRange { from, to }).contains(&requested.version)
}

/// The result's statement for a version that has not been measured, or that was fitted without
/// an established difference from the reference firmware (docs/04 §2, docs/08).
fn firmware_note(serving: Option<&looklab_wasm::dto::FirmwareServingDto>) -> Option<String> {
    let serving = serving?;
    match serving.composition {
        looklab_schema::FirmwareComposition::Unmeasured => {
            let measured = serving.reference.as_ref().map_or_else(
                || "this camera's reference firmware".to_owned(),
                |reference| format!("firmware {}", reference.version.as_str()),
            );
            Some(match &serving.requested {
                Some(requested) if outside_recorded_range(serving) => format!(
                    "Measured on {measured}; your firmware ({}) is outside the range we have recorded; not measured.",
                    requested.version.as_str()
                ),
                Some(requested) => format!(
                    "Measured on {measured}; your version ({}) has not been measured.",
                    requested.version.as_str()
                ),
                None => format!("Measured on {measured}; your version has not been measured."),
            })
        }
        looklab_schema::FirmwareComposition::Fitted => {
            let evidence = serving.evidence.as_ref()?;
            let version = serving.requested.as_ref().map_or_else(
                || "this firmware".to_owned(),
                |firmware| format!("firmware {}", firmware.version.as_str()),
            );
            Some(format!(
                "Fitted on photos from {version}; {}.",
                identification(evidence)
            ))
        }
        looklab_schema::FirmwareComposition::Reference => None,
    }
}

/// What a typed table's evidence lets the page say, in the words of docs/08.
fn identification(evidence: &looklab_schema::FirmwareEvidence) -> String {
    use looklab_schema::{NotResolvedReason, TrainingIdentification};
    match evidence.training_identification {
        TrainingIdentification::Resolved => "estimated, not independently checked".to_owned(),
        TrainingIdentification::NotResolved { reason } => format!(
            "difference from the reference firmware not established ({})",
            match reason {
                NotResolvedReason::SharedUnit => {
                    "its photos share a batch with the reference firmware's photos, so the difference can't be checked independently"
                }
                NotResolvedReason::SingleUnit => "based on one batch of photos",
                NotResolvedReason::NoMatchedSupport => {
                    "its photos and the reference firmware's photos do not cover the same exposures, white balance and colours"
                }
                NotResolvedReason::RankDeficient => {
                    "its photos cannot separate a tone difference from a colour difference"
                }
                NotResolvedReason::NotEvaluated => {
                    "the comparison with the reference firmware was not run"
                }
            }
        ),
    }
}

fn firmware_detail(serving: &looklab_wasm::dto::FirmwareServingDto) -> String {
    let state = match serving.composition {
        looklab_schema::FirmwareComposition::Reference if serving.reference.is_none() => {
            "firmware state not recorded for this model".to_owned()
        }
        looklab_schema::FirmwareComposition::Reference => "reference firmware".to_owned(),
        looklab_schema::FirmwareComposition::Fitted => match &serving.evidence {
            Some(evidence) => format!(
                "fitted on photos from this firmware; {}",
                identification(evidence)
            ),
            None => "fitted on photos from this firmware".to_owned(),
        },
        looklab_schema::FirmwareComposition::Unmeasured if outside_recorded_range(serving) => {
            "reference composition, outside the recorded range, not measured".to_owned()
        }
        looklab_schema::FirmwareComposition::Unmeasured => {
            "reference composition, not measured".to_owned()
        }
    };
    let version = serving.requested.as_ref().map_or_else(
        || "not stated".to_owned(),
        |firmware| firmware.version.as_str().to_owned(),
    );
    format!(
        "Firmware: {version} · {state} · range {}–{}",
        serving.range_from, serving.range_to
    )
}

fn excluded_note(excluded: &[looklab_publish::ExcludedSim]) -> Option<String> {
    if excluded.is_empty() {
        return None;
    }
    let items: Vec<String> = excluded
        .iter()
        .map(|entry| {
            let reason = match entry.reason {
                looklab_publish::SimExclusion::NoPublishedLook => "no published look",
                looklab_publish::SimExclusion::NoResponse => "no published response",
                looklab_publish::SimExclusion::NoRealization => "no camera settings model selected",
                looklab_publish::SimExclusion::UnacceptedRealization => {
                    "the camera settings model did not pass its checks"
                }
                looklab_publish::SimExclusion::TargetIneligible => {
                    "the saved target cannot be used for new matches"
                }
                looklab_publish::SimExclusion::UnassessedRealization => {
                    "only older, unchecked files exist"
                }
                looklab_publish::SimExclusion::MissingFirmware => {
                    "no model for your firmware version"
                }
            };
            format!("{} ({reason})", data::sim_name(&entry.sim))
        })
        .collect();
    Some(format!("Not considered: {}.", items.join(", ")))
}

fn menu_value(value: &str) -> String {
    match value {
        "dr100" => "DR100".into(),
        "dr200" => "DR200".into(),
        "dr400" => "DR400".into(),
        value => value.replace('_', " "),
    }
}

fn menu_entry_value(
    entry: &looklab_wasm::dto::CardEntryDto,
    body: Option<&looklab_publish::BodyPage>,
    settings: &looklab_model::realization::Settings,
) -> String {
    let step = body
        .and_then(|body| body.epochs.first())
        .and_then(|epoch| {
            epoch
                .controls
                .iter()
                .find(|control| control.key == entry.key)
        })
        .and_then(|control| control.step.as_deref())
        .and_then(|step| looklab_schema::Rational::parse_step(step).ok());
    let physical = step.and_then(|step| match settings.get(&entry.key) {
        Some(looklab_model::realization::ControlValue::Step(value)) => step.checked_mul_i64(*value),
        _ => None,
    });
    if let Some(value) = physical {
        let sign = if value.num >= 0 { "+" } else { "" };
        let units = MenuUnit::from_formatted_value(&entry.value).suffix();
        let mut denominator = step.map(|step| step.den).unwrap_or(1);
        while denominator.is_multiple_of(2) {
            denominator /= 2;
        }
        while denominator.is_multiple_of(5) {
            denominator /= 5;
        }
        if denominator == 1 {
            format!("{sign}{}{units}", value.to_f64())
        } else {
            format!("{sign}{value}{units}")
        }
    } else {
        menu_value(&entry.value)
    }
}

fn region_name(region: &str) -> String {
    match region.to_ascii_lowercase().as_str() {
        "neutral" | "neutrals" => "greys".to_owned(),
        "magenta" => "magentas".to_owned(),
        "red" => "reds".to_owned(),
        "blue" => "blues".to_owned(),
        "green" => "greens".to_owned(),
        "yellow" => "yellows".to_owned(),
        other => other.replace('_', " "),
    }
}

#[component]
fn TargetCardDownload(
    slug: looklab_model::file::Slug,
    version: looklab_model::file::LookVersion,
) -> impl IntoView {
    let message = RwSignal::new(None::<String>);
    let available = RwSignal::new(None::<bool>);
    let scope = RwSignal::new(None::<(looklab_publish::SelectionScope, Vec<String>)>);
    let approximated = RwSignal::new(false);
    let experimental = RwSignal::new(false);
    let check_slug = slug.clone();
    let check_version = version.clone();
    Effect::new(move |_| {
        let slug = check_slug.clone();
        let version = check_version.clone();
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            let ready = match data::fetch_index().await {
                Ok(index) => index
                    .looks
                    .iter()
                    .find(|look| look.slug == slug)
                    .is_some_and(|look| {
                        let Some(entry) =
                            look.versions.iter().find(|entry| entry.version == version)
                        else {
                            return false;
                        };
                        approximated.set(entry.approximated);
                        experimental
                            .set(entry.support == looklab_publish::PublishedSupport::EarlyEstimate);
                        let (computed, blockers) =
                            crate::selection::catalog_version_scope(look, &version, &index);
                        scope.set(Some((computed, blockers)));
                        entry.card_eligible
                            && entry.permits_new_outputs()
                            && computed != looklab_publish::SelectionScope::Unassessed
                    }),
                Err(_) => false,
            };
            available.set(Some(ready));
        });
    });
    let card_name = crate::files::card_filename(slug.as_str());
    let card_button_name = card_name.clone();
    let download = Callback::new(move |()| {
        let slug = slug.clone();
        let version = version.clone();
        let card_name = card_name.clone();
        spawn_local(async move {
            let result = data::card(slug.as_str(), version.as_str(), data::CardUse::Download)
                .await
                .and_then(|bytes| {
                    crate::files::download(&card_name, &bytes, "application/octet-stream")
                });
            message.set(result.err());
        });
    });
    view! {
        {move || scope.get().map(|(scope, blockers)| view! {
            <p class="muted">{data::selection_scope_label(scope)}</p>
            {blockers.into_iter().map(|blocker| view! { <p class="notice">{blocker}</p> }).collect_view()}
        })}
        {move || (available.get() == Some(true)).then(|| view! {
            <p>"Custom firmware can load this look's firmware card. It does not use a camera settings model."</p>
            <p class="muted">{format!("File name: {card_button_name}")}</p>
            <button on:click=move |_| download.run(())>{format!("Download {card_button_name}")}</button>
            <p class="muted">"Checked against the version's file list. This download does not use a camera settings model or a matching result."</p>
        })}
        {move || (available.get() == Some(true) && experimental.get()).then(|| view! {
            <p class="notice" role="note">
                "This card is experimental: the target is an early estimate, and no region has been checked against independent photos yet. "
                <a href=crate::base::site_url("/contribute/wanted")>"Help with a few more shots →"</a>
            </p>
            <p class="muted">"More independent photos, from different scenes, help check this look."</p>
            <p class="muted">"There is no editing-app export for this target. Export validation needs a supported probe, and this target has none yet."</p>
        })}
        {move || (available.get() == Some(false)).then(|| view! {
            <p class="muted">{if approximated.get() {
                "This version has no firmware card. It approximates a declared base, so it is an experimental approximation, not the base itself."
            } else {
                match scope.get() {
                    Some((looklab_publish::SelectionScope::Experimental, _)) => {
                        "This version has no firmware card in its published files."
                    }
                    _ => "This version has no firmware card.",
                }
            }}</p>
            <a href=crate::base::site_url("/contribute/wanted")>"Help with a few more shots →"</a>
        })}
        {move || message.get().map(|message| view! { <p role="alert">{message}</p> })}
    }
}

#[component]
fn PreviewFailure(error: String) -> impl IntoView {
    view! {
        <p role="alert">"The preview could not load. Check your connection and reopen this recipe."</p>
        <ui::Disclosure summary="Preview details".to_owned()>
            <p>{error}</p>
        </ui::Disclosure>
    }
}

enum MenuUnit {
    Scalar,
    ExposureStops,
}

impl MenuUnit {
    fn from_formatted_value(value: &str) -> Self {
        if value.ends_with(" EV") {
            Self::ExposureStops
        } else {
            Self::Scalar
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Scalar => "",
            Self::ExposureStops => " EV",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use looklab_match::{Emphasis, PreparedTarget, Suggestion, TargetSpec, settings_card, synth};
    use looklab_model::realization::{
        ControlSupport, ControlValueEvidence, EvidenceKind, Settings, Support,
    };

    #[test]
    fn a_typed_unmeasured_version_resolves_to_this_range_and_is_not_measured() {
        let measured = vec![looklab_schema::FirmwareId::parse("fujifilm/x-m1@1:1.00").unwrap()];
        let range = |from: &str, to: &str| looklab_schema::FirmwareRange {
            from: from.parse().unwrap(),
            to: to.parse().unwrap(),
        };
        let ranges = looklab_schema::EpochRanges::new(vec![
            (1, range("1.00", "1.50")),
            (2, range("2.00", "2.99")),
        ]);
        let here = Some((&ranges, 1));
        assert_eq!(typed_firmware("", &measured, here), (None, None));
        // Inside the range, and between the ranges (provisionally this epoch).
        for accepted in ["1.50", "1.51"] {
            assert_eq!(
                typed_firmware(accepted, &measured, here),
                (
                    Some(
                        looklab_schema::FirmwareId::parse(&format!("fujifilm/x-m1@1:{accepted}"))
                            .unwrap()
                    ),
                    None
                ),
                "{accepted}"
            );
        }
        for rejected in ["2.10", "1.00", "one"] {
            let (choice, error) = typed_firmware(rejected, &measured, here);
            assert_eq!(choice, None, "{rejected}");
            assert!(error.is_some(), "{rejected}");
        }
    }

    #[test]
    fn the_result_states_unmeasured_and_unresolved_firmware() {
        let reference = looklab_schema::FirmwareId::parse("fujifilm/x-m1@1:1.00").unwrap();
        let mut serving = looklab_wasm::dto::FirmwareServingDto {
            composition: looklab_schema::FirmwareComposition::Reference,
            requested: Some(reference.clone()),
            reference: Some(reference),
            evidence: None,
            range_from: "1.00".to_owned(),
            range_to: "1.50".to_owned(),
        };
        assert_eq!(firmware_note(Some(&serving)), None);
        serving.composition = looklab_schema::FirmwareComposition::Unmeasured;
        serving.requested =
            Some(looklab_schema::FirmwareId::parse("fujifilm/x-m1@1:1.50").unwrap());
        assert_eq!(
            firmware_note(Some(&serving)).as_deref(),
            Some("Measured on firmware 1.00; your version (1.50) has not been measured.")
        );
        serving.requested =
            Some(looklab_schema::FirmwareId::parse("fujifilm/x-m1@1:1.60").unwrap());
        assert_eq!(
            firmware_note(Some(&serving)).as_deref(),
            Some(
                "Measured on firmware 1.00; your firmware (1.60) is outside the range we have recorded; not measured."
            )
        );
        assert!(firmware_detail(&serving).contains("outside the recorded range"));
        serving.requested = None;
        assert_eq!(
            firmware_note(Some(&serving)).as_deref(),
            Some("Measured on firmware 1.00; your version has not been measured.")
        );
        serving.composition = looklab_schema::FirmwareComposition::Fitted;
        serving.requested =
            Some(looklab_schema::FirmwareId::parse("fujifilm/x-m1@1:1.50").unwrap());
        assert_eq!(firmware_note(Some(&serving)), None, "a legacy fitted entry");
        serving.evidence = Some(looklab_schema::FirmwareEvidence {
            native_units: 1,
            retained_rows: 300,
            matched_units: Some([0, 0]),
            rank: None,
            conditioned_on: Some(looklab_schema::EvidenceConditioning::EndpointLookHeld),
            training_identification: looklab_schema::TrainingIdentification::NotResolved {
                reason: looklab_schema::NotResolvedReason::SingleUnit,
            },
        });
        assert_eq!(
            firmware_note(Some(&serving)).as_deref(),
            Some(
                "Fitted on photos from firmware 1.50; difference from the reference firmware not established (based on one batch of photos)."
            )
        );
        assert!(firmware_detail(&serving).contains("not established (based on one batch"));
        if let Some(evidence) = &mut serving.evidence {
            evidence.training_identification = looklab_schema::TrainingIdentification::Resolved;
        }
        assert_eq!(
            firmware_note(Some(&serving)).as_deref(),
            Some("Fitted on photos from firmware 1.50; estimated, not independently checked.")
        );
    }

    fn rendered_link(optimizer: &str) -> Permalink {
        Permalink {
            target_slug: "target".to_owned(),
            target_version: "1.0.0".to_owned(),
            base_slug: "base".to_owned(),
            base_version: "1.0.0".to_owned(),
            body: "fujifilm/x-t5".to_owned(),
            epoch: 1,
            sim: "classic_chrome".to_owned(),
            crm_version: 1,
            input_transform_version: 1,
            realization_params_version: 1,
            epoch_map_version: 0,
            probe_set: looklab_model::ProbeSetVersion::V1,
            optimizer: optimizer.to_owned(),
            metric: looklab_match::ScoringMetric::RenderedPostClipV1,
            output: Some(looklab_match::OutputContext {
                target: looklab_match::OutputPin::new(looklab_schema::OutputEncoding::Srgb, 0.03)
                    .expect("pin"),
                camera: looklab_match::OutputPin::new(looklab_schema::OutputEncoding::Srgb, 0.03)
                    .expect("pin"),
            }),
            emphasis: Emphasis::Balanced,
            seed: 7,
            sources: looklab_match::PermalinkSources::default(),
            calibration: looklab_match::Calibration::default(),
            selection: None,
            recipe: None,
        }
    }

    #[test]
    fn a_superseded_saved_link_reruns_with_the_notice() {
        let saved = Permalink::parse(
            &rendered_link(looklab_match::SUPERSEDED_OPTIMIZER_VERSION).canonical(),
        )
        .expect("a looklab-match/2 link decodes");
        let rerun = rendered_link(looklab_match::OPTIMIZER_VERSION).canonical();
        assert_eq!(replay_notice(&saved, true, &rerun), Ok(Some(RERUN_NOTICE)));
    }

    #[test]
    fn a_superseded_query_link_reruns_silently() {
        let query = rendered_link(looklab_match::SUPERSEDED_OPTIMIZER_VERSION);
        let rerun = rendered_link(looklab_match::OPTIMIZER_VERSION).canonical();
        assert_eq!(replay_notice(&query, false, &rerun), Ok(None));
    }

    #[test]
    fn a_pinned_recipe_link_keeps_its_recorded_settings() {
        let current = rendered_link(looklab_match::OPTIMIZER_VERSION).canonical();
        let settings = Settings::new().with(
            looklab_schema::ControlKey::new("highlight_tone").expect("key"),
            looklab_model::realization::ControlValue::Step(3),
        );
        let pinned_text = pin_recipe(&current, &settings).expect("pin");
        let pinned = Permalink::parse(&pinned_text).expect("pinned link");
        assert_eq!(pinned.recipe, Some(settings));
        assert_eq!(replay_notice(&pinned, true, &pinned_text), Ok(None));
        assert!(replay_notice(&pinned, true, &current).is_err());
    }

    #[test]
    fn copied_match_score_preserves_adjustment_uncertainty_states() {
        let plan = synth::plan();
        let probes = synth::probes();
        let body = synth::body(4).expect("synthetic body");
        let function = body.target();
        let target = PreparedTarget::new(TargetSpec {
            probes: &probes,
            function: &function,
            uncertainty: None,
            emphasis: Emphasis::Balanced,
            tau: 1.0,
            support_sigma: 1.5,
            density_floor: None,
            appearance: body.appearance(),
        })
        .expect("target");
        let mut card = looklab_wasm::dto::CardDto::from_card(
            &settings_card(
                &target,
                &plan,
                &body.model,
                &Suggestion {
                    sim: body.model.sim().clone(),
                    settings: plan.default.clone(),
                    objective: 0.0,
                    median_delta_e: 0.0,
                    p95_delta_e: 0.0,
                    max_delta_e: 0.0,
                    sigma_band: None,
                    response_covariance_absence: None,
                    response_covariance_basis: Default::default(),
                    weight_basis: Default::default(),
                    metric: target.metric(),
                    output: None,
                },
            )
            .expect("card"),
        );
        let scores = format!(
            "Predicted median ΔE {:.2}; p95 {:.2}.",
            card.median_delta_e, card.p95_delta_e
        );
        let assessment = format!(
            "Independently assessed: 0 of {} declared points.",
            card.reachability.declared
        );
        for (band, expected) in [
            (
                Some(0.0),
                "No fitted setting adjustment contributes uncertainty at these settings.",
            ),
            (
                Some(1.25),
                "Estimated uncertainty from setting adjustments: 1.25 ΔE.",
            ),
            (None, "Uncertainty from setting adjustments is unassessed."),
        ] {
            card.sigma_band = band;
            card.response_band_basis = ResponseBandBasis::ClusterCorrected;
            let copied = recipe_text(&card, None, &plan.default);
            assert!(copied.contains(&format!("{scores}\n{expected} Overall match uncertainty has not been measured.\n{assessment}")), "{copied}");
            assert!(
                !copied.contains("90% band") && !copied.contains("marginal band"),
                "{copied}"
            );
        }
    }

    #[test]
    fn copied_settings_label_an_uncovered_control_as_prior_driven() {
        let plan = synth::plan();
        let probes = synth::probes();
        let mut body = synth::body(4).expect("synthetic body");
        let target_function = body.target();
        let target = PreparedTarget::new(TargetSpec {
            probes: &probes,
            function: &target_function,
            uncertainty: None,
            emphasis: Emphasis::Balanced,
            tau: 1.0,
            support_sigma: 1.5,
            density_floor: None,
            appearance: body.appearance(),
        })
        .expect("target");
        let domain = plan
            .domains
            .iter()
            .find(|domain| {
                domain.values.len() >= 2
                    && body
                        .model
                        .crm
                        .controls
                        .iter()
                        .any(|control| control.key == domain.key)
            })
            .expect("a fitted control");
        let default = domain.values[domain.default].clone();
        let chosen = domain
            .values
            .iter()
            .find(|value| **value != default)
            .expect("a non-default value")
            .clone();
        body.model.crm.support = Support {
            controls: vec![ControlSupport {
                key: domain.key.clone(),
                default: default.clone(),
                observed: vec![default],
                evidence: Vec::new(),
            }],
        };
        let settings = Settings::new().with(domain.key.clone(), chosen.clone());
        let suggestion = Suggestion {
            sim: body.model.sim().clone(),
            settings: settings.clone(),
            objective: 0.0,
            median_delta_e: 0.0,
            p95_delta_e: 0.0,
            max_delta_e: 0.0,
            sigma_band: None,
            response_covariance_absence: None,
            response_covariance_basis: Default::default(),
            weight_basis: Default::default(),
            metric: target.metric(),
            output: None,
        };
        let card = settings_card(&target, &plan, &body.model, &suggestion).expect("card");
        let text = recipe_text(
            &looklab_wasm::dto::CardDto::from_card(&card),
            None,
            &settings,
        );
        let line = text
            .lines()
            .find(|line| line.starts_with(&format!("{}:", menu_name(domain.key.as_str()))))
            .expect("control line");
        assert!(line.ends_with(", prior-driven (no coverage)"), "{text}");
        for entry in &card.entries {
            let prefix = format!("{}:", menu_name(entry.key.as_str()));
            assert!(
                text.lines()
                    .filter(|line| line.starts_with(&prefix))
                    .all(|line| !line.contains("uncertainty")),
                "{text}"
            );
        }
        assert_eq!(text.matches("prior-driven").count(), 1, "{text}");

        body.model.crm.support.controls[0]
            .observed
            .push(chosen.clone());
        for kind in [
            None,
            Some(EvidenceKind::Pinned),
            Some(EvidenceKind::RecipeOnly),
        ] {
            body.model.crm.support.controls[0].evidence = kind
                .map(|kind| ControlValueEvidence {
                    value: chosen.clone(),
                    kind,
                })
                .into_iter()
                .collect();
            let card = settings_card(&target, &plan, &body.model, &suggestion).expect("card");
            let text = recipe_text(
                &looklab_wasm::dto::CardDto::from_card(&card),
                None,
                &settings,
            );
            let line = text
                .lines()
                .find(|line| line.starts_with(&format!("{}:", menu_name(domain.key.as_str()))))
                .expect("control line");
            assert_eq!(
                line.ends_with(", brightness at this setting is estimated, not measured"),
                kind == Some(EvidenceKind::RecipeOnly),
                "{text}"
            );
            assert!(!line.contains("prior-driven"));
            assert!(!line.contains("uncertainty"));
        }
    }
}
