// SPDX-License-Identifier: AGPL-3.0-or-later
//! Small presentational helpers shared by the pages.

use leptos::prelude::*;
use looklab_publish::{GateCheck, GateCheckOutcome, LookStatus};

#[path = "components/mod.rs"]
pub mod components;
pub use components::*;

pub(crate) const PLATFORM_STORE_UNDETECTED_NOTICE: &str = "No built-in passkey store was detected. Use a password manager, your phone, or a security key.";

#[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
export function looklabPaint() {
    return new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
}
"#)]
extern "C" {
    #[wasm_bindgen::prelude::wasm_bindgen(js_name = looklabPaint)]
    fn paint_frame() -> js_sys::Promise;
}

pub(crate) async fn paint_browser() {
    let _ = wasm_bindgen_futures::JsFuture::from(paint_frame()).await;
}

/// A page's loaded name, keyed by the path it was loaded for.
#[derive(Clone, Copy)]
pub(crate) struct PageName(pub(crate) RwSignal<Option<(String, String)>>);

/// Uses `name` in the browser tab title while the current path stays open.
pub(crate) fn name_page(name: &str) {
    if let Some(PageName(signal)) = use_context::<PageName>() {
        let path = crate::base::page_path(&window().location().pathname().unwrap_or_default());
        signal.set(Some((path, name.to_owned())));
    }
}

/// Sets the browser tab title; `None` leaves only the site name.
pub(crate) fn set_page_title(page: Option<&str>) {
    document()
        .set_title(&page.map_or_else(|| "looklab".to_owned(), |page| format!("{page} · looklab")));
}

pub fn camera_kind_label(kind: looklab_publish::BodyKind) -> &'static str {
    match kind {
        looklab_publish::BodyKind::Camera => "Camera",
        looklab_publish::BodyKind::Software => "Editing app",
    }
}

pub fn mapping_status_label(status: looklab_publish::MappingStatus) -> &'static str {
    match status {
        looklab_publish::MappingStatus::Provisional => "Not yet confirmed from a sample file",
        looklab_publish::MappingStatus::FixtureBacked => "Confirmed from a sample file",
    }
}

pub fn loading() -> impl IntoView {
    view! { <p class="muted" role="status">"Loading…"</p> }
}

pub fn failure(message: &str) -> impl IntoView + use<> {
    crate::prefetch::route_rendered();
    view! {
        <div class="error" role="alert">
            <strong>"Could not load this page."</strong>
            <p>{message.to_owned()}</p>
        </div>
    }
}

/// The notice on pages whose actions need the API.
pub fn preview_notice() -> impl IntoView + use<> {
    view! {
        <div class="preview-notice" role="note">
            <strong>"Sharing is turned off in this demo."</strong>
            <p>"You can still explore looks and process your photos on this device."</p>
        </div>
    }
}

/// The notice shown wherever the whole public catalog has no published look.
pub fn no_published_looks() -> impl IntoView + use<> {
    view! {
        <EmptyState
            title="No looks are published yet".to_owned()
            message="looklab measures a camera's color from RAW and straight-from-camera JPEG pairs that people share. A look appears once enough of those pairs have been measured and checked. Photos from more shoots let the settings it gives you be checked too.".to_owned()
        >
            <p class="field-row">
                <a class="button" href=crate::base::site_url("/contribute")>"Share photos you already have"</a>
                <a href=crate::base::site_url("/contribute/wanted#where-things-stand")>"See where things stand for each camera →"</a>
                <a href=crate::base::site_url("/about/how-it-works")>"How looks are made →"</a>
            </p>
        </EmptyState>
    }
}

pub fn timestamp(seconds: i64) -> String {
    let millis = seconds as f64 * 1000.0;
    let date = js_sys::Date::new(&millis.into());
    String::from(date.to_iso_string())
}

#[component]
pub fn StatusBadge(status: LookStatus) -> impl IntoView {
    view! { <Badge status/> }
}

#[component]
pub fn Gates(checks: Vec<GateCheck>) -> impl IntoView {
    view! {
        <table class="data-table">
            <caption>"Release gates"</caption>
            <thead>
                <tr><th scope="col">"Gate"</th><th scope="col">"Result"</th><th scope="col">"Detail"</th></tr>
            </thead>
            <tbody>
                {checks
                    .into_iter()
                    .map(|check| {
                        view! {
                            <tr>
                                <th scope="row">{check.name}</th>
                                <td>
                                    {match check.outcome {
                                        Some(GateCheckOutcome::NotApplicable) => view! { <span>"not applicable"</span> }.into_any(),
                                        Some(GateCheckOutcome::Insufficient) => view! { <span class="fail">"insufficient"</span> }.into_any(),
                                        _ if check.passed => view! { <span class="pass">"passed"</span> }.into_any(),
                                        _ => view! { <span class="fail">"failed"</span> }.into_any(),
                                    }}
                                </td>
                                <td>{check.detail.unwrap_or_default()}</td>
                            </tr>
                        }
                    })
                    .collect_view()}
            </tbody>
        </table>
    }
}

/// A `looklab-report` SVG fragment, with the report's palette and labels.
#[component]
pub fn Plot(
    title: String,
    svg: String,
    #[prop(optional)] split: Option<looklab_report::PriorDrivenSplit>,
) -> impl IntoView {
    view! {
        <figure class="plot">
            <figcaption>{title}</figcaption>
            <div class="plot-body" inner_html=svg></div>
            {split.map(|split| view! { <p class="muted prior-driven">{split.note()}</p> })}
        </figure>
    }
}
