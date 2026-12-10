// SPDX-License-Identifier: AGPL-3.0-or-later
//! Compact evidence status marks with hover, focus and tap explanations (docs/08 §7.2).

use std::sync::atomic::{AtomicUsize, Ordering};

use leptos::prelude::*;
use looklab_publish::SelectionScope;
use wasm_bindgen::JsCast;

static NEXT_STATUS_ID: AtomicUsize = AtomicUsize::new(0);

/// A look's empirical scope as an icon, plus a link to wanted shots when an
/// active evidence request names missing evidence. Each mark explains itself
/// in a tooltip on hover or focus.
#[component]
pub fn StatusMarks(
    scope: SelectionScope,
    #[prop(optional)] blockers: Vec<String>,
    #[prop(optional_no_strip)] evidence: Option<String>,
    /// Shows each mark's words next to its icon.
    #[prop(optional)]
    labelled: bool,
    /// Places the marks over the top-right corner of the enclosing preview.
    #[prop(optional)]
    overlay: bool,
) -> impl IntoView {
    let id = NEXT_STATUS_ID.fetch_add(1, Ordering::Relaxed);
    let label = crate::data::selection_scope_label(scope);
    let scope_tip = format!("status-{id}-scope");
    let wanted_tip = format!("status-{id}-wanted");
    view! {
        <div class="status-marks" class:overlay=overlay class:labelled=labelled>
            <span class="status-mark">
                <button type="button" aria-label=label aria-describedby=scope_tip.clone() on:keydown=dismiss>
                    {scope_icon(scope)}
                    {labelled.then_some(label)}
                </button>
                <span role="tooltip" id=scope_tip class="status-tip">{scope_explanation(scope, &blockers)}</span>
            </span>
            {evidence.map(|detail| view! {
                <span class="status-mark">
                    <a href=crate::base::site_url("/contribute/wanted") aria-label="More photos wanted"
                        aria-describedby=wanted_tip.clone() on:keydown=dismiss>
                        <svg class="status-icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false">
                            <path d="M4 8.5h3.2L9 6h6l1.8 2.5H20V19H4z"/>
                            <circle cx="12" cy="13.5" r="3.2"/>
                        </svg>
                        {labelled.then_some("More photos wanted")}
                    </a>
                    <span role="tooltip" id=wanted_tip class="status-tip">
                        {format!("More photos wanted. {detail} More independent photos, from different scenes, help check this look.")}
                    </span>
                </span>
            })}
        </div>
    }
}

/// Escape hides a focused mark's tooltip.
fn dismiss(event: web_sys::KeyboardEvent) {
    if event.key() == "Escape"
        && let Some(element) = event
            .target()
            .and_then(|target| target.dyn_into::<web_sys::HtmlElement>().ok())
    {
        let _ = element.blur();
    }
}

fn scope_explanation(scope: SelectionScope, blockers: &[String]) -> String {
    let (lead, fallback) = match scope {
        SelectionScope::Qualified => (
            "Measured for these settings.",
            "Checked against independent photos.",
        ),
        SelectionScope::Experimental => (
            "Experimental.",
            "No checked result covers these settings yet.",
        ),
        SelectionScope::Unassessed => ("Not checked.", "No current check covers this version."),
    };
    let detail = if blockers.is_empty() {
        fallback.to_owned()
    } else {
        blockers.join(" ")
    };
    format!("{lead} {detail}")
}

fn scope_icon(scope: SelectionScope) -> impl IntoView {
    match scope {
        SelectionScope::Qualified => view! {
            <svg class="status-icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false">
                <circle cx="12" cy="12" r="9"/>
                <path d="M8 12.5l2.5 2.5L16 9.5"/>
            </svg>
        }
        .into_any(),
        SelectionScope::Experimental => view! {
            <svg class="status-icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false">
                <path d="M9.5 3.5h5M10.5 3.5v6L6 17.5a1.6 1.6 0 0 0 1.4 2.5h9.2a1.6 1.6 0 0 0 1.4-2.5l-4.5-8v-6M8 15h8"/>
            </svg>
        }
        .into_any(),
        SelectionScope::Unassessed => view! {
            <svg class="status-icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false">
                <circle cx="12" cy="12" r="9"/>
                <path d="M9.6 9.4a2.5 2.5 0 1 1 3.4 2.3c-.6.3-1 .8-1 1.5v.6M12 16.8v.2"/>
            </svg>
        }
        .into_any(),
    }
}
