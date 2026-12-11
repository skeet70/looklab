// SPDX-License-Identifier: AGPL-3.0-or-later
//! Per-image status for the signed-in browser ([docs/06 §4](../../../docs/06-privacy-and-payload.md)).

use leptos::prelude::*;
use leptos::task::spawn_local;
use serde::Deserialize;

use crate::data::{ContributionWait, Load};
use crate::ui;

#[derive(Clone, Debug)]
enum FeedError {
    Ended,
    Message(String),
}

impl From<String> for FeedError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct StatusResponse {
    #[serde(rename = "credential")]
    _credential: String,
    activities: Vec<ActivityView>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ActivitySource {
    Send,
    Activity,
}

#[derive(Clone, Debug, Deserialize)]
struct ActivityView {
    source: ActivitySource,
    created_at: i64,
    contributions: Vec<ContributionView>,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(transparent)]
struct ContributionId(String);

impl core::fmt::Display for ContributionId {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl PartialEq for ContributionId {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for ContributionId {}

impl PartialOrd for ContributionId {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ContributionId {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct ContributionView {
    id: ContributionId,
    status: ContributionStatus,
    render_class: RenderClass,
    deferred_until: Option<i64>,
    created_at: i64,
    body_id: String,
    intent: IntentView,
    target_look: Option<String>,
    sim_key: Option<looklab_upload::SimKey>,
    images: Vec<ImageFeedView>,
    #[serde(default)]
    new_camera: bool,
    #[serde(default)]
    body_rejected: bool,
    #[serde(default)]
    firmware_provisional: bool,
    waiting: Option<ContributionWait>,
    #[serde(default)]
    uses: Vec<ScopedUseView>,
    #[serde(default)]
    fit_sample_notices: Vec<looklab_schema::FitSampleNotice>,
    #[serde(default)]
    pinned_capture_notices: Vec<looklab_schema::PinnedCaptureNotice>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum IntentView {
    Native,
    Recipe,
    Card,
}

/// A contribution whose firmware an open range update covers (docs/07).
const PROVISIONAL_FIRMWARE: &str =
    "firmware outside the range we have recorded; a range update is under review";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(from = "String")]
enum RenderClass {
    Colour,
    Monochrome,
    Unknown,
}

impl From<String> for RenderClass {
    fn from(value: String) -> Self {
        match value.as_str() {
            "colour" => Self::Colour,
            "monochrome" => Self::Monochrome,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(from = "String")]
enum ContributionStatus {
    Pending,
    Accepted,
    Quarantined,
    Withdrawn,
    Unknown,
}

impl From<String> for ContributionStatus {
    fn from(value: String) -> Self {
        match value.as_str() {
            "pending" => Self::Pending,
            "accepted" => Self::Accepted,
            "quarantined" => Self::Quarantined,
            "withdrawn" => Self::Withdrawn,
            _ => Self::Unknown,
        }
    }
}

impl ContributionStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "Received",
            Self::Accepted => "Counted",
            Self::Quarantined => "Set aside",
            Self::Withdrawn => "Withdrawn",
            Self::Unknown => "Awaiting an update",
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
struct ApplicabilityView {
    state: String,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct ScopedUseView {
    fit: Option<looklab_schema::FamilyTargetId>,
    capability: String,
    outcome: String,
    #[serde(default)]
    selection: Option<String>,
    applicability: ApplicabilityView,
}

impl ScopedUseView {
    fn label(&self) -> String {
        let scope = match (self.selection.as_deref(), self.outcome.as_str()) {
            (Some("qualified"), "pass") => "measured",
            (Some("experimental"), "pass") => "gate-passing experimental",
            (None, "pass") => "assessed, not currently selected",
            _ => "incomplete assessment",
        };
        let applicability = if self.applicability.state == "current" {
            String::new()
        } else {
            format!(
                " ({})",
                self.applicability
                    .reason
                    .as_deref()
                    .unwrap_or(self.applicability.state.as_str())
            )
        };
        let fit = self
            .fit
            .as_ref()
            .map_or_else(String::new, |fit| format!(" for {}", fit.to_key()));
        format!(
            "{scope} {}{}{fit}{applicability}",
            self.capability.replace('_', " "),
            self.outcome_suffix()
        )
    }

    fn outcome_suffix(&self) -> String {
        match self.outcome.as_str() {
            "pass" => String::new(),
            other => format!(" ({})", other.replace('_', " ")),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
struct ImageFeedView {
    id: String,
    status: ImageStatus,
    reason: Option<String>,
    rms_de: Option<f64>,
    #[serde(default)]
    uses: Vec<ScopedUseView>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(from = "String")]
enum ImageStatus {
    Pending,
    Accepted,
    DownWeighted,
    Quarantined,
    Unknown,
}

impl From<String> for ImageStatus {
    fn from(value: String) -> Self {
        match value.as_str() {
            "pending" => Self::Pending,
            "accepted" => Self::Accepted,
            "down_weighted" => Self::DownWeighted,
            "quarantined" => Self::Quarantined,
            _ => Self::Unknown,
        }
    }
}

impl ImageStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "Waiting for review",
            Self::Accepted => "Counted",
            Self::DownWeighted => "Counted less",
            Self::Quarantined => "Set aside",
            Self::Unknown => "Awaiting an update",
        }
    }
}

#[component]
pub fn MyContributions() -> impl IntoView {
    let session = crate::session::use_session();
    let state = RwSignal::new(Load::<StatusResponse>::Loading);
    let ended = RwSignal::new(false);
    let available = crate::base::server_available();

    Effect::new(move |_| {
        if !available {
            return;
        }
        spawn_local(async move {
            let result = async {
                let request = crate::webauthn::signed_get(
                    "/api/session/status",
                    looklab_upload::RequestDomain::ContributionFeed,
                )
                .await?;
                let response = request.send().await.map_err(|error| error.to_string())?;
                if crate::webauthn::clock_skew(&response).await {
                    return Err(FeedError::Message(
                        crate::webauthn::SignInError::ClockSkew.to_string(),
                    ));
                }
                if crate::webauthn::session_ended(response.status()) {
                    return Err(FeedError::Ended);
                }
                if !response.ok() {
                    return Err(FeedError::Message(format!(
                        "Couldn't load your contributions (HTTP {}). Try again.",
                        response.status()
                    )));
                }
                response
                    .json::<StatusResponse>()
                    .await
                    .map_err(|error| FeedError::Message(error.to_string()))
            }
            .await;
            match result {
                Ok(response) => state.set(Load::Ready(response)),
                Err(FeedError::Ended) => ended.set(true),
                Err(FeedError::Message(error)) => state.set(Load::Failed(error)),
            }
        });
    });

    view! {
        <h1>"Your contributions"</h1>
        {(!available).then(ui::preview_notice)}
        {move || {
            if !available {
                return ().into_any();
            }
            if ended.get() {
                return view! {
                    <section class="account-intro">
                        <p role="alert">"Your sign-in has ended."</p>
                        <button on:click=move |_| session.dialog_open.set(true)>"Sign in again"</button>
                    </section>
                }.into_any();
            }
            match state.get() {
                Load::Loading => ui::loading().into_any(),
                Load::Failed(error) => ui::failure(&error).into_any(),
                Load::Ready(response) => view! {
                    <Feed response/>
                }.into_any(),
            }
        }}
    }
}

#[component]
fn Feed(response: StatusResponse) -> impl IntoView {
    view! {
        {if response.activities.is_empty() {
            view! {
                <section class="panel">
                    <h2>"Your first contribution starts here"</h2>
                    <p>"Share RAW and JPEG pairs to help measure your camera's looks. Your photos stay on your device."</p>
                    <a href=crate::base::site_url("/contribute")>"See ways to help"</a>
                </section>
            }.into_any()
        } else {
            response
                .activities
                .into_iter()
                .map(activity_panel)
                .collect_view()
                .into_any()
        }}
    }
}

fn activity_panel(activity: ActivityView) -> impl IntoView {
    let summary = ActivitySummary::of(&activity);
    let kind = match activity.source {
        ActivitySource::Send => "Submission",
        ActivitySource::Activity => "Earlier activity",
    };
    let heading = format_day(activity.created_at);
    let meta = summary.meta_line();
    let deferred_until = summary.deferred_until;
    let withdrawn =
        summary.contributions > 0 && summary.withdrawn_contributions == summary.contributions;
    let contribution_ids = activity
        .contributions
        .iter()
        .filter(|contribution| contribution.status != ContributionStatus::Withdrawn)
        .map(|contribution| contribution.id.clone())
        .collect::<Vec<_>>();
    let renewals = activity
        .contributions
        .iter()
        .filter(|contribution| {
            matches!(
                contribution.waiting,
                Some(ContributionWait::SettingsMapping)
            )
        })
        .filter_map(|contribution| Some((contribution.id.clone(), contribution.deferred_until?)))
        .collect::<Vec<_>>();
    let priority_expiries = activity
        .contributions
        .iter()
        .filter(|contribution| {
            matches!(
                contribution.waiting,
                Some(ContributionWait::DynamicRangePriority)
            )
        })
        .filter_map(|contribution| Some((contribution.images.len(), contribution.deferred_until?)))
        .collect::<Vec<_>>();
    let technical = activity.contributions;
    view! {
        <section class="panel contribution-activity">
            <h2>{heading}</h2>
            <p class="activity-meta muted">{format!("{kind} · {meta}")}</p>
            {activity_status(summary.into_feedback())}
            {deferred_until.map(|until| view! {
                <p class="muted">{format!(
                    "Kept until {} for monochrome model development, then deleted unless the measurements enter monochrome analysis first. No published Look is promised.",
                    format_day(until)
                )}</p>
            })}
            {priority_expiries.into_iter().map(|(count, until)| view! {
                <p class="muted">{format!("{count} DR-P renders retained until {} to investigate this camera mode. Not yet used in fitting or matching.", format_day(until))}</p>
            }).collect_view()}
            {renewals.into_iter().map(|(id, until)| view! {
                <RetentionRenewal id until/>
            }).collect_view()}
            {(!withdrawn).then(move || view! {
                <div class="field-row"><Withdrawal contribution_ids=contribution_ids/></div>
            })}
            <ui::Disclosure summary="Technical details".to_owned()>
                {technical_table(technical)}
            </ui::Disclosure>
        </section>
    }
}

fn activity_status(feedback: ActivityFeedback) -> impl IntoView {
    let ActivityFeedback {
        label,
        detail,
        reasons,
    } = feedback;
    view! {
        <p class="activity-status"><strong>{label}</strong> " · " {detail}</p>
        {(!reasons.is_empty()).then(move || view! {
            <ul class="activity-reasons">
                {reasons.into_iter().map(|reason| view! { <li>{reason}</li> }).collect_view()}
            </ul>
        })}
    }
}

struct ActivityFeedback {
    label: String,
    detail: String,
    reasons: Vec<String>,
}

#[derive(Default)]
struct ActivitySummary {
    contributions: usize,
    withdrawn_contributions: usize,
    photos: usize,
    cameras: Vec<String>,
    looks: Vec<String>,
    accepted: usize,
    down_weighted: usize,
    quarantined: usize,
    pending: usize,
    unknown: usize,
    withdrawn: usize,
    deferred: usize,
    deferred_until: Option<i64>,
    body_rejected: usize,
    waiting: usize,
    waiting_settings: usize,
    waiting_for_fit: usize,
    priority: usize,
    pinned_unused: usize,
    used_fits: Vec<String>,
    measured_uses: usize,
    experimental_uses: usize,
    reasons: Vec<String>,
}

impl ActivitySummary {
    fn into_feedback(self) -> ActivityFeedback {
        let (label, detail) = self.status_line();
        ActivityFeedback {
            label,
            detail,
            reasons: self.reasons,
        }
    }

    fn of(activity: &ActivityView) -> Self {
        let mut summary = Self::default();
        let mut pinned_used_reasons = Vec::new();
        let mut pinned_unused_reasons = Vec::new();
        for contribution in &activity.contributions {
            summary.contributions += 1;
            summary.photos += contribution.images.len();
            push_unique(&mut summary.cameras, camera_label(&contribution.body_id));
            if !matches!(
                contribution.waiting,
                Some(ContributionWait::SettingsMapping)
            ) {
                push_unique(&mut summary.looks, look_label(contribution));
            }
            if contribution.status == ContributionStatus::Withdrawn {
                summary.withdrawn_contributions += 1;
                summary.withdrawn += contribution.images.len();
                continue;
            }
            if matches!(
                contribution.waiting,
                Some(ContributionWait::DynamicRangePriority)
            ) {
                summary.priority += contribution.images.len();
                continue;
            }
            if matches!(
                contribution.waiting,
                Some(ContributionWait::SettingsMapping)
            ) {
                summary.waiting_settings += contribution.images.len();
                continue;
            }
            if contribution.new_camera && !contribution.body_rejected {
                push_unique(
                    &mut summary.reasons,
                    format!(
                        "{} is new here. Your photos are in. Its looks will be marked experimental.",
                        camera_label(&contribution.body_id)
                    ),
                );
            }
            if contribution.body_rejected {
                summary.body_rejected += contribution.images.len();
                for image in &contribution.images {
                    if let Some(reason) = &image.reason {
                        push_unique(&mut summary.reasons, reason.clone());
                    }
                }
                continue;
            }
            if let Some(ContributionWait::InputTransform { source }) = &contribution.waiting {
                summary.waiting += contribution.images.len();
                push_unique(
                    &mut summary.reasons,
                    format!(
                        "Waiting for {source} for {}.",
                        camera_label(&contribution.body_id)
                    ),
                );
            }
            let waiting_for_fit = match &contribution.waiting {
                Some(ContributionWait::NumericalProgress { message }) => {
                    summary.waiting_for_fit += contribution.images.len();
                    push_unique(&mut summary.reasons, message.clone());
                    true
                }
                _ => false,
            };
            for use_ in &contribution.uses {
                summary.note_use(use_);
            }
            for notice in &contribution.fit_sample_notices {
                push_unique(
                    &mut summary.reasons,
                    crate::data::fit_sample_notice_label(notice),
                );
            }
            for notice in &contribution.pinned_capture_notices {
                let reasons = if notice.used_while_other_stage_waits() {
                    &mut pinned_used_reasons
                } else {
                    &mut pinned_unused_reasons
                };
                push_unique(
                    reasons,
                    crate::data::pinned_capture_status(notice).to_owned(),
                );
            }
            if contribution.deferred() {
                summary.deferred += contribution.images.len();
                summary.deferred_until = summary.deferred_until.max(contribution.deferred_until);
                continue;
            }
            for image in &contribution.images {
                for use_ in &image.uses {
                    summary.note_use(use_);
                }
                let pinned_unused = contribution.pinned_capture_notices.iter().any(|notice| {
                    notice.eligibility.unusable.is_some() && notice.image.as_str() == image.id
                });
                match image.status {
                    ImageStatus::Accepted | ImageStatus::DownWeighted if pinned_unused => {
                        summary.pinned_unused += 1
                    }
                    ImageStatus::Accepted => summary.accepted += 1,
                    ImageStatus::DownWeighted => summary.down_weighted += 1,
                    ImageStatus::Quarantined => summary.quarantined += 1,
                    ImageStatus::Pending => {
                        if contribution.status == ContributionStatus::Quarantined {
                            summary.quarantined += 1;
                        } else if pinned_unused {
                            summary.pinned_unused += 1;
                        } else if !waiting_for_fit {
                            summary.pending += 1;
                        }
                    }
                    ImageStatus::Unknown => {
                        if contribution.status == ContributionStatus::Quarantined {
                            summary.quarantined += 1;
                        } else {
                            summary.unknown += 1;
                        }
                    }
                }
                if let Some(reason) = &image.reason {
                    push_unique(&mut summary.reasons, reason.clone());
                }
            }
        }
        summary.reasons.extend(pinned_used_reasons);
        summary.reasons.extend(pinned_unused_reasons);
        summary
    }

    fn note_use(&mut self, use_: &ScopedUseView) {
        match (use_.selection.as_deref(), use_.outcome.as_str()) {
            (Some("qualified"), "pass") => self.measured_uses += 1,
            (Some("experimental"), "pass") => self.experimental_uses += 1,
            _ => return,
        }
        if let Some(fit) = &use_.fit {
            push_unique(&mut self.used_fits, fit.to_key());
        }
    }

    fn meta_line(&self) -> String {
        let mut parts = vec![format!(
            "{} {}",
            self.photos,
            if self.photos == 1 { "photo" } else { "photos" }
        )];
        if !self.cameras.is_empty() {
            parts.push(if self.cameras.len() == 1 {
                format!("Camera {}", self.cameras[0])
            } else {
                format!("Cameras {}", self.cameras.join(", "))
            });
        }
        if !self.looks.is_empty() {
            parts.push(self.looks.join(", "));
        }
        parts.join(" · ")
    }

    fn status_line(&self) -> (String, String) {
        if self.contributions > 0 && self.withdrawn_contributions == self.contributions {
            return (
                "Withdrawn".to_owned(),
                "These photos no longer count toward new models.".to_owned(),
            );
        }
        let mut counts = Vec::new();
        if self.accepted > 0 {
            counts.push(format!("{} counted", self.accepted));
        }
        if self.down_weighted > 0 {
            counts.push(format!("{} counted less", self.down_weighted));
        }
        if self.quarantined > 0 {
            counts.push(format!("{} set aside", self.quarantined));
        }
        if self.body_rejected > 0 {
            counts.push(format!(
                "{} received but unused: camera registration rejected",
                self.body_rejected
            ));
        }
        if self.waiting > 0 {
            counts.push(format!("{} waiting for an input transform", self.waiting));
        }
        if self.waiting_settings > 0 {
            counts.push(format!(
                "{} not checked yet, waiting for a camera settings mapping",
                self.waiting_settings
            ));
        }
        if self.waiting_for_fit > 0 {
            counts.push(format!(
                "{} waiting for the model fit",
                self.waiting_for_fit
            ));
        }
        if self.priority > 0 {
            counts.push(format!(
                "{} DR-P recorded; not yet used in fitting or matching",
                self.priority
            ));
        }
        if self.pinned_unused > 0 {
            counts.push(format!(
                "{} received, not used for this fit",
                self.pinned_unused
            ));
        }
        let pending = self.pending.saturating_sub(self.waiting);
        if pending > 0 {
            counts.push(format!("{pending} awaiting a fit"));
        }
        if self.unknown > 0 {
            counts.push(format!("{} awaiting an update", self.unknown));
        }
        if self.deferred > 0 {
            counts.push(format!("{} awaiting monochrome analysis", self.deferred));
        }
        if self.withdrawn > 0 {
            counts.push(format!("{} withdrawn", self.withdrawn));
        }
        let label = if self.measured_uses > 0 {
            "Used in a measured check"
        } else if self.experimental_uses > 0 {
            "Used to check an experimental model"
        } else if self.accepted > 0 || self.down_weighted > 0 {
            "Checked"
        } else if self.pending > 0
            || self.deferred > 0
            || self.body_rejected > 0
            || self.waiting_settings > 0
            || self.waiting_for_fit > 0
            || self.priority > 0
            || self.pinned_unused > 0
        {
            "Received"
        } else if self.quarantined > 0 {
            "Set aside"
        } else if self.withdrawn > 0 {
            "Partly withdrawn"
        } else {
            "Awaiting an update"
        };
        let detail = if self.measured_uses > 0 {
            format!(
                "{} scoped uses contributed to a measured model. {}",
                self.measured_uses,
                counts.join(" · ")
            )
        } else if self.experimental_uses > 0 {
            format!(
                "{} scoped uses contributed to a gate-passing experimental model. {}",
                self.experimental_uses,
                counts.join(" · ")
            )
        } else if counts.is_empty() {
            "Waiting for status.".to_owned()
        } else {
            counts.join(" · ")
        };
        let detail = if self.used_fits.is_empty() {
            detail
        } else {
            format!("Used in {}. {detail}", self.used_fits.join(", "))
        };
        (label.to_owned(), detail)
    }
}

fn push_unique(values: &mut Vec<String>, value: String) {
    if !value.is_empty() && !values.contains(&value) {
        values.push(value);
    }
}

fn camera_label(body_id: &str) -> String {
    let (make, model) = body_id.split_once('/').unwrap_or(("", body_id));
    let make = title_words(make);
    let model = model
        .split('-')
        .map(capitalize)
        .collect::<Vec<_>>()
        .join("-");
    match (make.is_empty(), model.is_empty()) {
        (true, _) => model,
        (_, true) => make,
        _ => format!("{make} {model}"),
    }
}

fn look_label(contribution: &ContributionView) -> String {
    match contribution.intent {
        IntentView::Native => contribution.sim_key.as_ref().map_or_else(
            || "Camera look not determined".to_owned(),
            |key| format!("Built-in {}", title_words(key.as_str())),
        ),
        IntentView::Recipe => contribution
            .target_look
            .as_deref()
            .map(|look| format!("Recipe for {}", title_words(look)))
            .unwrap_or_else(|| "Recipe".to_owned()),
        IntentView::Card => "Card scan".to_owned(),
    }
}

fn title_words(value: &str) -> String {
    value
        .split(['-', '_'])
        .map(capitalize)
        .collect::<Vec<_>>()
        .join(" ")
}

fn capitalize(value: &str) -> String {
    let mut characters = value.chars();
    match characters.next() {
        Some(first) => first.to_uppercase().chain(characters).collect(),
        None => String::new(),
    }
}

impl ContributionView {
    fn deferred(&self) -> bool {
        self.render_class == RenderClass::Monochrome && self.status == ContributionStatus::Pending
    }
}

fn technical_table(contributions: Vec<ContributionView>) -> impl IntoView {
    view! {
        <table class="data-table">
            <caption>"Contribution records"</caption>
            <thead>
                <tr>
                    <th scope="col">"Contribution"</th>
                    <th scope="col">"Image"</th>
                    <th scope="col">"Received"</th>
                    <th scope="col">"Contribution status"</th>
                    <th scope="col">"Render class"</th>
                    <th scope="col">"Kept until"</th>
                    <th scope="col">"Image status"</th>
                    <th scope="col">"RMS ΔE"</th>
                    <th scope="col">"Reason"</th>
                </tr>
            </thead>
            <tbody>
                {contributions
                    .into_iter()
                    .flat_map(|contribution| {
                        let id = contribution.id.to_string();
                        let received = format_date(contribution.created_at);
                        let deferred = contribution.deferred();
                        let waiting_settings = matches!(contribution.waiting, Some(ContributionWait::SettingsMapping));
                        let priority = matches!(contribution.waiting, Some(ContributionWait::DynamicRangePriority));
                        let status = if contribution.status == ContributionStatus::Withdrawn {
                            contribution.status.as_str().to_owned()
                        } else if priority {
                            "DR-P recorded; not yet used in fitting or matching".to_owned()
                        } else if contribution.body_rejected {
                            "Received, unused: camera registration rejected".to_owned()
                        } else if waiting_settings {
                            "Received, not checked yet: waiting for camera settings".to_owned()
                        } else if let Some(ContributionWait::InputTransform { source }) = &contribution.waiting {
                            format!("Received, waiting for {source}")
                        } else if let Some(ContributionWait::NumericalProgress { message }) = &contribution.waiting {
                            message.clone()
                        } else if deferred {
                            "received, awaiting monochrome analysis".to_owned()
                        } else {
                            contribution.status.as_str().to_owned()
                        };
                        let status = if contribution.firmware_provisional {
                            format!("{status}; {PROVISIONAL_FIRMWARE}")
                        } else {
                            status
                        };
                        let render = if waiting_settings {
                            "Not checked"
                        } else {
                            match contribution.render_class {
                                RenderClass::Colour => "Colour",
                                RenderClass::Monochrome => "B&W",
                                RenderClass::Unknown => "Unknown",
                            }
                        };
                        let contribution_uses = contribution.uses.clone();
                        let mut fit_notices = contribution.fit_sample_notices.iter()
                            .map(crate::data::fit_sample_notice_label)
                            .collect::<Vec<_>>();
                        for notice in &contribution.pinned_capture_notices {
                            push_unique(&mut fit_notices, crate::data::pinned_capture_status(notice).to_owned());
                        }
                        let kept = if deferred || waiting_settings || priority {
                            contribution
                                .deferred_until
                                .map(format_date)
                                .unwrap_or_else(|| "—".to_owned())
                        } else {
                            "—".to_owned()
                        };
                        if contribution.images.is_empty() {
                            vec![view! {
                                <tr>
                                    <th scope="row">{id.clone()}</th>
                                    <td>"—"</td>
                                    <td>{received.clone()}</td>
                                    <td>{status.clone()}</td>
                                    <td>{render}</td>
                                    <td>{kept.clone()}</td>
                                    <td>"—"</td>
                                    <td>"—"</td>
                                    <td>{fit_notices.join("; ")}</td>
                                </tr>
                            }.into_any()]
                        } else {
                            contribution
                                .images
                                .into_iter()
                                .map(|image| {
                                    let image_status = if waiting_settings {
                                        "Not checked yet".to_owned()
                                    } else if priority {
                                        "Retained pending mode support".to_owned()
                                    } else if deferred {
                                        "received, awaiting monochrome analysis".to_owned()
                                    } else {
                                        image.status.as_str().to_owned()
                                    };
                                    let rms = image
                                        .rms_de
                                        .map(|value| format!("{value:.2}"))
                                        .unwrap_or_else(|| "—".to_owned());
                                    let uses = image
                                        .uses
                                        .iter()
                                        .map(ScopedUseView::label)
                                        .chain(contribution_uses.iter().map(ScopedUseView::label))
                                        .chain(fit_notices.iter().cloned())
                                        .collect::<Vec<_>>()
                                        .join("; ");
                                    let reason = match (image.reason, uses.is_empty()) {
                                        (Some(reason), true) => reason,
                                        (Some(reason), false) => format!("{reason}; {uses}"),
                                        (None, false) => uses,
                                        (None, true) => String::new(),
                                    };
                                    view! {
                                        <tr>
                                            <th scope="row">{id.clone()}</th>
                                            <td>{image.id}</td>
                                            <td>{received.clone()}</td>
                                            <td>{status.clone()}</td>
                                            <td>{render}</td>
                                            <td>{kept.clone()}</td>
                                            <td>{image_status}</td>
                                            <td>{rms}</td>
                                            <td>{reason}</td>
                                        </tr>
                                    }
                                    .into_any()
                                })
                                .collect::<Vec<_>>()
                        }
                    })
                    .collect_view()}
            </tbody>
        </table>
    }
}

#[component]
fn RetentionRenewal(id: ContributionId, until: i64) -> impl IntoView {
    let deadline = RwSignal::new(until);
    let busy = RwSignal::new(false);
    let failed = RwSignal::new(false);
    view! {
        <p class="muted">{move || format!("Unchecked photos are kept until {} unless checked or renewed. You can withdraw them at any time.", format_day(deadline.get()))}</p>
        <button type="button" disabled=move || busy.get() on:click=move |_| {
            let id = id.clone();
            busy.set(true);
            failed.set(false);
            spawn_local(async move {
                let result = async {
                    contribution_action(&[id], looklab_upload::RequestDomain::RenewSettingsRetention, "/api/contributions/renew")
                        .await?
                        .json::<i64>().await.map_err(|error| error.to_string())
                }.await;
                match result {
                    Ok(until) => deadline.set(until),
                    Err(_) => failed.set(true),
                }
                busy.set(false);
            });
        }>"Keep these photos for another 180 days"</button>
        {move || failed.get().then(|| view! {
            <p role="status">"The retention date was not extended. Refresh to see whether these photos are still waiting."</p>
        })}
    }
}

async fn contribution_action(
    ids: &[ContributionId],
    domain: looklab_upload::RequestDomain,
    path: &str,
) -> Result<gloo_net::http::Response, String> {
    let capacity = ids.iter().map(|id| id.0.len()).sum::<usize>() + ids.len().saturating_sub(1);
    let mut canonical = String::with_capacity(capacity);
    for id in ids {
        if !canonical.is_empty() {
            canonical.push('\n');
        }
        canonical.push_str(&id.0);
    }
    let signed = crate::webauthn::authorized_json(domain, canonical.as_bytes()).await?;
    #[derive(serde::Serialize)]
    struct RequestBody<'a> {
        nonce: &'a str,
        session_signature: looklab_upload::SessionSignature,
        contribution_ids: &'a [ContributionId],
    }
    let body = RequestBody {
        nonce: &signed.nonce,
        session_signature: signed.session_signature,
        contribution_ids: ids,
    };
    let response = signed
        .post(&crate::base::api_url(path), &body)
        .await?
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.ok() {
        return Err(format!(
            "Contribution action returned HTTP {}",
            response.status()
        ));
    }
    Ok(response)
}

#[component]
fn Withdrawal(contribution_ids: Vec<ContributionId>) -> impl IntoView {
    let busy = RwSignal::new(false);
    let message = RwSignal::new(None::<String>);
    let done = RwSignal::new(false);
    view! {
        <button type="button" disabled=move || busy.get() || done.get() on:click=move |_| {
            let mut ids = contribution_ids.clone();
            busy.set(true);
            spawn_local(async move {
                ids.sort();
                ids.dedup();
                let result = contribution_action(&ids, looklab_upload::RequestDomain::Withdraw, "/api/withdraw").await;
                match result {
                    Ok(_) => { done.set(true); message.set(Some("Withdrawn. These photos no longer count toward new models.".to_owned())); }
                    Err(_) => message.set(Some("Withdrawal did not finish. Try again with the profile that shared these photos.".to_owned())),
                }
                busy.set(false);
            });
        }>"Withdraw these photos"</button>
        {move || message.get().map(|message| view! {
            <p role="status">{message}</p>
        })}
    }
}

fn format_date(seconds: i64) -> String {
    let millis = (seconds as f64) * 1000.0;
    js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(millis))
        .to_iso_string()
        .as_string()
        .unwrap_or_default()
}

fn format_day(seconds: i64) -> String {
    let millis = (seconds as f64) * 1000.0;
    let text = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(millis))
        .to_locale_date_string("en", &wasm_bindgen::JsValue::UNDEFINED)
        .as_string()
        .unwrap_or_default();
    if text.is_empty() {
        format_date(seconds)
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn received_photos_show_the_model_wait_and_its_reason() {
        let activity: ActivityView = serde_json::from_str(
            r#"{"source":"send","created_at":1700000000,"contributions":[
                {"id":"sample","status":"pending","render_class":"colour","created_at":1700000000,
                 "body_id":"fujifilm/x-t5","intent":"native",
                 "waiting":{"reason":"numerical_progress","message":"The fit could not finish with the current measurements."},
                 "images":[{"id":"photo","status":"pending"}]}
            ]}"#,
        )
        .unwrap();
        let feedback = ActivitySummary::of(&activity).into_feedback();
        assert_eq!(feedback.label, "Received");
        assert_eq!(feedback.detail, "1 waiting for the model fit");
        assert_eq!(
            feedback.reasons,
            ["The fit could not finish with the current measurements."]
        );
    }

    #[test]
    fn retained_priority_is_not_counted_as_bad_measurement_or_fit_wait() {
        let activity: ActivityView = serde_json::from_str(
            r#"{"source":"send","created_at":1700000000,"contributions":[
                {"id":"sample","status":"quarantined","render_class":"colour","created_at":1700000000,
                 "body_id":"fujifilm/x100vi","intent":"native","deferred_until":1715552000,
                 "waiting":{"reason":"dynamic_range_priority"},
                 "images":[{"id":"photo","status":"quarantined"}]},
                {"id":"ordinary","status":"accepted","render_class":"colour","created_at":1700000000,
                 "body_id":"fujifilm/x100vi","intent":"native",
                 "images":[{"id":"ordinary-photo","status":"accepted"}]}
            ]}"#,
        ).unwrap();
        let summary = ActivitySummary::of(&activity);
        assert_eq!(summary.priority, 1);
        assert_eq!(summary.accepted, 1);
        assert_eq!(summary.quarantined, 0);
        assert_eq!(summary.waiting_for_fit, 0);
        assert!(
            summary
                .status_line()
                .1
                .contains("DR-P recorded; not yet used in fitting or matching")
        );
    }

    #[test]
    fn existing_model_use_stays_visible_with_a_numerical_wait() {
        let activity: ActivityView = serde_json::from_str(
            r#"{"source":"send","created_at":1700000000,"contributions":[
                {"id":"sample","status":"accepted","render_class":"colour","created_at":1700000000,
                 "body_id":"fujifilm/x-t5","intent":"native",
                 "waiting":{"reason":"numerical_progress","message":"The shared Look fit could not make further progress."},
                 "images":[{"id":"photo","status":"accepted","uses":[
                     {"capability":"color","outcome":"pass","selection":"qualified","applicability":{"state":"current"}}
                 ]}]}
            ]}"#,
        )
        .unwrap();
        let feedback = ActivitySummary::of(&activity).into_feedback();
        assert_eq!(feedback.label, "Used in a measured check");
        assert!(feedback.detail.contains("1 counted"));
        assert!(feedback.detail.contains("1 waiting for the model fit"));
        assert_eq!(
            feedback.reasons,
            ["The shared Look fit could not make further progress."]
        );
    }

    #[test]
    fn sample_exclusion_is_informational_for_a_counted_photo() {
        let activity: ActivityView = serde_json::from_str(
            r#"{"source":"send","created_at":1700000000,"contributions":[
                {"id":"sample","status":"accepted","render_class":"colour","created_at":1700000000,
                 "body_id":"fujifilm/x-t5","intent":"native",
                 "images":[{"id":"photo","status":"accepted"}],
                 "fit_sample_notices":[{"fit":{
                     "realization":{"body":"fujifilm/x-t5","epoch":1,"native_sim":"classic_chrome"},
                     "version":2,"target":{"family":"classic-chrome","version":1}
                 },"counts":{"used":80,"excluded":{"reason":"PinnedLookDomain","samples":1}}}]}
            ]}"#,
        )
        .unwrap();
        let feedback = ActivitySummary::of(&activity).into_feedback();
        assert_eq!(feedback.label, "Checked");
        assert!(feedback.detail.contains("1 counted"));
        let [notice] = feedback.reasons.as_slice() else {
            panic!("expected one fit notice");
        };
        assert!(notice.contains("1 sample fell outside the Look's range and wasn't used"));
        assert!(notice.contains("80 samples used"));
        assert!(notice.contains("revision 2"));
    }

    #[test]
    fn unusable_capture_is_an_informational_wait_for_an_accepted_upload() {
        let mut activity: ActivityView = serde_json::from_str(
            r#"{"source":"send","created_at":1700000000,"contributions":[
                {"id":"sample","status":"accepted","render_class":"colour","created_at":1700000000,
                  "body_id":"fujifilm/x-t5","intent":"native",
                  "images":[{"id":"a92a305e-86ec-44de-af91-03789e348084","status":"accepted"}],
                  "pinned_capture_notices":[{
                    "subject":{"body":"fujifilm/x-t5","epoch":1,"native_sim":"classic_chrome"},
                    "target":{"family":"classic-chrome","version":1},
                    "scope":"realization","fit_digest":"0000000000000000000000000000000000000000000000000000000000000000",
                    "waiting":"NoUsableCapture","completed":true,"contribution":"b92a305e-86ec-44de-af91-03789e348084",
                    "image":"a92a305e-86ec-44de-af91-03789e348084",
                    "eligibility":{"image":0,"offered":5,"used":0,"excluded":{"reason":"PinnedLookDomain","samples":3},
                      "unusable":"StartingStateOutsidePinnedLookDomain","starting_nuisances":{"exposure":1.0,"wb_log_r":0.0,"wb_log_b":0.0}}
                }]}
            ]}"#,
        ).unwrap();
        let feedback = ActivitySummary::of(&activity).into_feedback();
        assert_eq!(feedback.label, "Received");
        assert!(
            feedback
                .detail
                .contains("1 received, not used for this fit")
        );
        assert_eq!(
            feedback.reasons,
            [
                "Your upload is kept. This fit couldn't be run yet: the photos' starting exposure or white balance fall outside the range the Look covers. A moderator can see the details."
            ]
        );

        use looklab_schema::{PinnedFitScope, RealizationRevisionId};
        let revision = RealizationRevisionId::new("published-recipe").unwrap();
        let waiting = &mut activity.contributions[0].pinned_capture_notices[0];
        waiting.complementary_published_revision = Some(revision.clone());
        let mut used = activity.contributions[0].clone();
        used.intent = IntentView::Recipe;
        let notice = &mut used.pinned_capture_notices[0];
        notice.scope = PinnedFitScope::Recipe;
        notice.published_revision = Some(revision);
        notice.complementary_waiting = notice.waiting.take();
        notice.complementary_published_revision = None;
        notice.eligibility.used = 5;
        notice.eligibility.excluded.samples = 0;
        notice.eligibility.unusable = None;
        activity.contributions.push(used);
        let feedback = ActivitySummary::of(&activity).into_feedback();
        assert_eq!(
            feedback.reasons,
            [
                "Your recipe renders were used.",
                "Your built-in look photos with default settings are kept but couldn't be used for this fit yet: their starting exposure or white balance falls outside the range the Look covers.",
            ]
        );
        activity.contributions[0].pinned_capture_notices[0].scope = PinnedFitScope::Recipe;
        activity.contributions[1].pinned_capture_notices[0].scope = PinnedFitScope::Realization;
        let feedback = ActivitySummary::of(&activity).into_feedback();
        assert_eq!(
            feedback.reasons,
            [
                "Your built-in look photos with default settings were used.",
                "Your recipe renders are kept but couldn't be used for this fit yet: their starting exposure or white balance falls outside the range the Look covers.",
            ]
        );
    }
}
