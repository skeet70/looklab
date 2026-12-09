// SPDX-License-Identifier: AGPL-3.0-or-later
//! The moderation queue and signed decisions ([docs/08 §6](../../../docs/08-ui.md)).

use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::components::A;
use looklab_publish::CredentialEvidenceAction;
use looklab_schema::{ManualCheckReviewStatus, ManualOwnerLinkage, ProposalRef};

use crate::data::{
    self, Decision, DecisionReceipt, Load, ModeratorProposal, NumericalBlocker,
    NumericalBlockerKind, ReviewQueue,
};
use crate::ui;

#[path = "review_actions.rs"]
mod actions;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReviewTab {
    Queue,
    Endorsements,
    Grants,
    Log,
}

impl ReviewTab {
    fn from_id(id: &ui::TabId) -> Self {
        match id.as_str() {
            "endorsements" => Self::Endorsements,
            "grants" => Self::Grants,
            "log" => Self::Log,
            _ => Self::Queue,
        }
    }
    fn id(self) -> ui::TabId {
        ui::TabId::new(match self {
            Self::Queue => "queue",
            Self::Endorsements => "endorsements",
            Self::Grants => "grants",
            Self::Log => "log",
        })
        .expect("static tab id")
    }
    fn label(self) -> &'static str {
        match self {
            Self::Queue => "Queue",
            Self::Endorsements => "Endorsements",
            Self::Grants => "Grants",
            Self::Log => "Log",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReviewTarget {
    Proposal(ProposalRef),
    FailedGate(usize),
    FitHold(usize),
    SerialReuse(usize),
    ManualConflict(usize),
    ManualCheck(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueFilter {
    All,
    Proposal(looklab_schema::ProposalKind),
    FailedGates,
    FitHolds,
    SharedCameras,
    CameraChecks,
}

impl QueueFilter {
    fn parse(value: &str) -> Self {
        match value {
            "failed-gates" => Self::FailedGates,
            "fit-holds" => Self::FitHolds,
            "shared-cameras" => Self::SharedCameras,
            "camera-checks" => Self::CameraChecks,
            _ => value.parse().map(Self::Proposal).unwrap_or(Self::All),
        }
    }
    fn matches(self, kind: looklab_schema::ProposalKind) -> bool {
        self == Self::All || self == Self::Proposal(kind)
    }
}

enum QueueError {
    Ended,
    Message(String),
}

#[component]
pub fn ModQueuePage() -> impl IntoView {
    let queue = RwSignal::new(Load::<ReviewQueue>::Loading);
    let selected = RwSignal::new(None::<ModeratorProposal>);
    let selected_proposal = selected;
    let selected_id = RwSignal::new(None::<ProposalRef>);
    let selected_alert = RwSignal::new(None::<ReviewTarget>);
    let reason = RwSignal::new(String::new());
    let receipt = RwSignal::new(None::<DecisionReceipt>);
    let notice = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let message = RwSignal::new(String::new());
    let available = crate::base::server_available();
    let profile = crate::session::use_session();
    let dialog = RwSignal::new(false);
    let pending_decision = RwSignal::new(Decision::Approve);
    let correction = RwSignal::new(None::<String>);
    let look_slug = RwSignal::new(String::new());
    let listing_notice = RwSignal::new(None::<String>);
    let revert_slug = RwSignal::new(String::new());
    let revert_version = RwSignal::new(String::new());
    let revert_rejected = RwSignal::new(String::new());
    let revert_reason = RwSignal::new(String::new());
    let revert_notice = RwSignal::new(None::<String>);
    let block_credential = RwSignal::new(String::new());
    let block_reason = RwSignal::new(String::new());
    let block_notice = RwSignal::new(None::<String>);
    let evidence_credential = RwSignal::new(String::new());
    let evidence_reason = RwSignal::new(String::new());
    let evidence_notice = RwSignal::new(None::<String>);
    let evidence_review = RwSignal::new(None::<data::CredentialEvidenceReview>);
    let reanchor_slug = RwSignal::new(String::new());
    let reanchor_version = RwSignal::new(String::new());
    let reanchor_reason = RwSignal::new(String::new());
    let reanchor_notice = RwSignal::new(None::<String>);
    let filter = RwSignal::new(QueueFilter::parse(
        leptos_router::hooks::use_query_map()
            .get_untracked()
            .get("filter")
            .unwrap_or_default()
            .as_str(),
    ));
    let tab_ui = RwSignal::new(ReviewTab::Queue.id());
    let tab = Memo::new(move |_| ReviewTab::from_id(&tab_ui.get()));
    let can_moderate = move || matches!(profile.state.get(), crate::session::SessionState::SignedIn(session) if session.roles.iter().any(|role| matches!(role, crate::webauthn::SessionRole::Moderator | crate::webauthn::SessionRole::Admin)));
    let tabs = move || {
        let mut tabs = Vec::new();
        if can_moderate() {
            tabs.push(ReviewTab::Queue);
        }
        if let crate::session::SessionState::SignedIn(session) = profile.state.get() {
            if session.tier == crate::webauthn::SessionTier::Seeder {
                tabs.push(ReviewTab::Endorsements);
            }
            if session.roles.contains(&crate::webauthn::SessionRole::Admin) {
                tabs.push(ReviewTab::Grants);
            }
        }
        tabs.push(ReviewTab::Log);
        tabs.into_iter()
            .map(|tab| ui::TabSpec {
                id: tab.id(),
                label: tab.label().to_owned(),
            })
            .collect::<Vec<_>>()
    };
    Effect::new(move |_| {
        if !can_moderate()
            && matches!(profile.state.get(), crate::session::SessionState::SignedIn(session) if session.tier == crate::webauthn::SessionTier::Seeder)
        {
            tab_ui.set(ReviewTab::Endorsements.id());
        }
    });

    let ended = RwSignal::new(false);
    let refresh = move || {
        spawn_local(async move {
            let result = async {
                let request = crate::webauthn::signed_get(
                    "/api/mod/queue",
                    looklab_upload::RequestDomain::ModQueue,
                )
                .await
                .map_err(|_| QueueError::Ended)?;
                let response = request
                    .send()
                    .await
                    .map_err(|error| QueueError::Message(error.to_string()))?;
                if crate::webauthn::clock_skew(&response).await {
                    return Err(QueueError::Message(
                        crate::webauthn::SignInError::ClockSkew.to_string(),
                    ));
                }
                if crate::webauthn::session_ended(response.status()) {
                    return Err(QueueError::Ended);
                }
                if !response.ok() {
                    return Err(QueueError::Message(format!(
                        "Couldn't load the review queue (HTTP {}). Try again.",
                        response.status()
                    )));
                }
                response
                    .json::<ReviewQueue>()
                    .await
                    .map_err(|error| QueueError::Message(error.to_string()))
            }
            .await;
            match result {
                Ok(loaded) => {
                    ended.set(false);
                    queue.set(Load::Ready(loaded));
                }
                Err(QueueError::Ended) => {
                    ended.set(true);
                    queue.set(Load::Loading);
                }
                Err(QueueError::Message(error)) => queue.set(Load::Failed(error)),
            }
        });
    };

    Effect::new(move |_| {
        if can_moderate() {
            refresh();
        } else {
            ended.set(false);
            queue.set(Load::Loading);
            selected.set(None);
            selected_id.set(None);
            selected_alert.set(None);
            dialog.set(false);
        }
    });

    let review = move |id: ProposalRef| {
        selected_alert.set(None);
        selected_id.set(Some(id.clone()));
        selected.set(None);
        receipt.set(None);
        notice.set(None);
        spawn_local(async move {
            match data::moderator_proposal(&id).await {
                Ok(proposal) if selected_id.get().as_ref() == Some(&id) => {
                    selected.set(Some(proposal))
                }
                Err(error) if selected_id.get().as_ref() == Some(&id) => notice.set(Some(error)),
                _ => {}
            }
        });
    };
    let activate = move |target: ReviewTarget| match target {
        ReviewTarget::Proposal(id) => review(id),
        target => {
            selected.set(None);
            selected_id.set(None);
            selected_alert.set(Some(target));
        }
    };

    let decide = move |decision: Decision| {
        let replacement = correction.get();
        let Some(id) = selected_id.get() else {
            notice.set(Some("Choose a queue item first.".to_owned()));
            return;
        };
        let reason = reason.get().trim().to_owned();
        if reason.is_empty() {
            notice.set(Some("A reason is required for every decision.".to_owned()));
            return;
        }
        busy.set(true);
        notice.set(None);
        receipt.set(None);
        spawn_local(async move {
            match data::decide(&id, decision, &reason, replacement.as_deref()).await {
                Ok(outcome) => {
                    receipt.set(Some(outcome));
                    dialog.set(false);
                    selected.set(None);
                    selected_id.set(None);
                    refresh();
                }
                Err(error) => notice.set(Some(error)),
            }
            busy.set(false);
        });
    };

    let moderate_listing = move |action: data::LookListingAction| {
        let look = look_slug.get_untracked().trim().to_owned();
        if look.is_empty() {
            listing_notice.set(Some("Enter the Look slug.".to_owned()));
            return;
        }
        let reason = reason.get_untracked().trim().to_owned();
        if reason.is_empty() {
            listing_notice.set(Some("A reason is required.".to_owned()));
            return;
        }
        busy.set(true);
        listing_notice.set(None);
        spawn_local(async move {
            let outcome = data::set_look_listing(action, &look, &reason).await;
            busy.set(false);
            listing_notice.set(Some(match outcome {
                Ok(()) => format!(
                    "{} {look}.",
                    match action {
                        data::LookListingAction::Hide => "Hidden",
                        data::LookListingAction::Remove => "Removed",
                        data::LookListingAction::Relist => "Relisted",
                    }
                ),
                Err(error) => error,
            }));
        });
    };

    let revert_look = move |_| {
        let look = revert_slug.get_untracked().trim().to_owned();
        if look.is_empty() {
            revert_notice.set(Some("Enter the Look slug.".to_owned()));
            return;
        }
        let version = match revert_version.get_untracked().trim().parse::<u32>() {
            Ok(version) if version > 0 => version,
            _ => {
                revert_notice.set(Some(
                    "Enter the published version number to restore.".to_owned(),
                ));
                return;
            }
        };
        let reason = revert_reason.get_untracked().trim().to_owned();
        if reason.is_empty() {
            revert_notice.set(Some("A reason is required.".to_owned()));
            return;
        }
        let rejected: Vec<String> = revert_rejected
            .get_untracked()
            .split(|character: char| character == ',' || character.is_whitespace())
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect();
        busy.set(true);
        revert_notice.set(None);
        spawn_local(async move {
            let outcome = data::revert_look(&look, version, &rejected, &reason).await;
            busy.set(false);
            revert_notice.set(Some(match outcome {
                Ok(receipt) => {
                    let restoration = match receipt.restoration {
                        data::Restoration::Current => "the current target",
                        data::Restoration::HistoricalNeedsRebuild { .. } => {
                            "a historical copy that needs rebuilding"
                        }
                    };
                    format!(
                        "Reverted {look} to version {} and published version {} as {restoration}.",
                        receipt.target_version, receipt.new_version
                    )
                }
                Err(error) => error,
            }));
        });
    };

    let block_intake = move |_| {
        let credential = block_credential.get_untracked().trim().to_owned();
        if credential.is_empty() {
            block_notice.set(Some("Enter the profile's internal ID.".to_owned()));
            return;
        }
        let reason = block_reason.get_untracked().trim().to_owned();
        if reason.is_empty() {
            block_notice.set(Some("A reason is required.".to_owned()));
            return;
        }
        busy.set(true);
        block_notice.set(None);
        spawn_local(async move {
            let outcome = data::block_intake(&credential, &reason).await;
            busy.set(false);
            block_notice.set(Some(match outcome {
                Ok(receipt) => format!(
                    "Blocked {} from new contributions. Withdrawal remains available.",
                    receipt.credential
                ),
                Err(error) => error,
            }));
        });
    };

    let review_evidence = move |text: String| {
        let Ok(credential) = uuid::Uuid::parse_str(text.trim()) else {
            evidence_notice.set(Some("Enter a valid profile internal ID.".to_owned()));
            return;
        };
        evidence_credential.set(credential.to_string());
        evidence_review.set(None);
        evidence_notice.set(None);
        busy.set(true);
        spawn_local(async move {
            match data::review_credential_evidence(credential).await {
                Ok(review) => evidence_review.set(Some(review)),
                Err(error) => evidence_notice.set(Some(error)),
            }
            busy.set(false);
        });
    };

    let moderate_evidence = move |action: CredentialEvidenceAction| {
        let Ok(credential) = uuid::Uuid::parse_str(evidence_credential.get_untracked().trim())
        else {
            return;
        };
        let reason = evidence_reason.get_untracked().trim().to_owned();
        if reason.is_empty() {
            evidence_notice.set(Some("A reason is required.".to_owned()));
            return;
        }
        evidence_notice.set(None);
        busy.set(true);
        spawn_local(async move {
            match data::set_credential_evidence(credential, action, &reason).await {
                Ok(status) => {
                    evidence_review.update(|review| {
                        if let Some(review) = review.as_mut() {
                            review.selected = status;
                        }
                    });
                    evidence_reason.set(String::new());
                    let message = match action {
                        CredentialEvidenceAction::Exclude => {
                            "Evidence excluded and new contributions blocked."
                        }
                        CredentialEvidenceAction::Restore => {
                            "Evidence eligibility restored. Separate intake blocks still apply."
                        }
                    };
                    evidence_notice.set(Some(message.to_owned()));
                }
                Err(error) => evidence_notice.set(Some(error)),
            }
            busy.set(false);
        });
    };

    let reanchor_look = move |_| {
        let look = reanchor_slug.get_untracked().trim().to_owned();
        if look.is_empty() {
            reanchor_notice.set(Some("Enter the Look slug.".to_owned()));
            return;
        }
        let version = match reanchor_version.get_untracked().trim().parse::<u32>() {
            Ok(version) if version > 0 => version,
            _ => {
                reanchor_notice.set(Some(
                    "Enter the released version number to anchor.".to_owned(),
                ));
                return;
            }
        };
        let reason = reanchor_reason.get_untracked().trim().to_owned();
        if reason.is_empty() {
            reanchor_notice.set(Some("A reason is required.".to_owned()));
            return;
        }
        busy.set(true);
        reanchor_notice.set(None);
        spawn_local(async move {
            let outcome = data::reanchor_look(&look, version, &reason).await;
            busy.set(false);
            reanchor_notice.set(Some(match outcome {
                Ok(receipt) => format!("Anchored {} at version {}.", receipt.look, receipt.version),
                Err(error) => error,
            }));
        });
    };

    let send_message = move |_| {
        let Some(id) = selected_id.get() else {
            return;
        };
        let body = message.get().trim().to_owned();
        if body.is_empty() {
            notice.set(Some("Write a message first.".to_owned()));
            return;
        }
        busy.set(true);
        notice.set(None);
        spawn_local(async move {
            if let Err(error) = data::moderator_message(&id, &body).await {
                notice.set(Some(error));
                busy.set(false);
                return;
            }
            message.set(String::new());
            match data::moderator_proposal(&id).await {
                Ok(proposal) if selected_id.get().as_ref() == Some(&id) => {
                    selected.set(Some(proposal))
                }
                Err(error) if selected_id.get().as_ref() == Some(&id) => notice.set(Some(error)),
                _ => {}
            }
            busy.set(false);
        });
    };

    view! {
        <div class="review-page">
        <Show when=move || profile.can_review() fallback=|| view! {
            <h1>"Review queue"</h1>
            <p>"This area is for community moderators."</p>
            <a href=crate::base::site_url("/community")>"Back to Community"</a>
        }>
        <h1>"Review queue"</h1>
        <p class="lede">"Check the evidence. Explain the decision. Help keep camera data useful."</p>
        {(!available).then(ui::preview_notice)}
        {move || notice.get().map(|text| view! {
            <p class="error" role="alert">{text}</p>
        })}
        <div class="review-look-actions" hidden=move || !available || !can_moderate()>
            <ui::Disclosure summary="Look actions".to_owned()>
                <div class="review-maintenance">
                    <section aria-labelledby="look-listing">
                        <h2 id="look-listing">"Look listing"</h2>
                        <p class="muted">"Hide or remove a LUT Look that a native Look supersedes, or relist one."</p>
                        <div class="review-form-grid">
                            <label for="mod-look-slug">"Look slug"
                                <input id="mod-look-slug" type="text" on:input=move |event| look_slug.set(event_target_value(&event))/>
                            </label>
                            <label for="mod-look-reason">"Reason"
                                <input id="mod-look-reason" type="text" on:input=move |event| reason.set(event_target_value(&event))/>
                            </label>
                        </div>
                        <div class="field-row">
                            <button type="button" id="mod-look-hide" disabled=move || busy.get() on:click=move |_| moderate_listing(data::LookListingAction::Hide)>"Hide"</button>
                            <button type="button" id="mod-look-remove" disabled=move || busy.get() on:click=move |_| moderate_listing(data::LookListingAction::Remove)>"Remove"</button>
                            <button type="button" id="mod-look-relist" disabled=move || busy.get() on:click=move |_| moderate_listing(data::LookListingAction::Relist)>"Relist"</button>
                        </div>
                        {move || listing_notice.get().map(|text| view! { <p class="muted" role="status">{text}</p> })}
                    </section>
                    <section aria-labelledby="look-revert">
                        <h2 id="look-revert">"Revert a Look"</h2>
                        <p class="muted">"Publish a released version's content as a new version and reject the named contributions. Other contributions from the same profile keep their weight."</p>
                        <div class="review-form-grid">
                            <label for="mod-revert-slug">"Look slug"
                                <input id="mod-revert-slug" type="text" on:input=move |event| revert_slug.set(event_target_value(&event))/>
                            </label>
                            <label for="mod-revert-version">"Version to restore"
                                <input id="mod-revert-version" type="number" min="1" on:input=move |event| revert_version.set(event_target_value(&event))/>
                            </label>
                            <label for="mod-revert-rejected">"Reject contributions (comma separated internal IDs)"
                                <input id="mod-revert-rejected" type="text" on:input=move |event| revert_rejected.set(event_target_value(&event))/>
                            </label>
                            <label for="mod-revert-reason">"Reason"
                                <input id="mod-revert-reason" type="text" on:input=move |event| revert_reason.set(event_target_value(&event))/>
                            </label>
                        </div>
                        <div class="field-row">
                            <button type="button" id="mod-revert-submit" disabled=move || busy.get() on:click=revert_look>"Revert and reject"</button>
                        </div>
                        {move || revert_notice.get().map(|text| view! { <p class="muted" role="status">{text}</p> })}
                    </section>
                    <section aria-labelledby="profile-block">
                        <h2 id="profile-block">"Block future contributions"</h2>
                        <p class="muted">"Denies new photo uploads, manual confirmations, proposals and fixture donations from one profile. Existing data, withdrawal and sign-in stay available."</p>
                        <div class="review-form-grid">
                            <label for="mod-block-credential">"Profile internal ID"
                                <input id="mod-block-credential" type="text" on:input=move |event| block_credential.set(event_target_value(&event))/>
                            </label>
                            <label for="mod-block-reason">"Reason"
                                <input id="mod-block-reason" type="text" on:input=move |event| block_reason.set(event_target_value(&event))/>
                            </label>
                        </div>
                        <div class="field-row">
                            <button type="button" id="mod-block-submit" disabled=move || busy.get() on:click=block_intake>"Block future contributions"</button>
                        </div>
                        {move || block_notice.get().map(|text| view! { <p class="muted" role="status">{text}</p> })}
                    </section>
                    <section aria-labelledby="profile-evidence">
                        <h2 id="profile-evidence">"Contributor evidence"</h2>
                        <p class="muted">"Exclude one profile's evidence from future fits and block its new contributions, or restore its eligibility. Sign-in, withdrawal and standing are unchanged."</p>
                        <div class="review-form-grid">
                            <label for="mod-evidence-credential">"Profile internal ID"
                                <input id="mod-evidence-credential" type="text"
                                    prop:value=move || evidence_credential.get()
                                    disabled=move || busy.get()
                                    on:input=move |event| {
                                        evidence_credential.set(event_target_value(&event));
                                        evidence_review.set(None);
                                        evidence_notice.set(None);
                                    }/>
                            </label>
                        </div>
                        <div class="field-row">
                            <button type="button" disabled=move || busy.get()
                                on:click=move |_| review_evidence(evidence_credential.get_untracked())>"Review profile"</button>
                        </div>
                        {move || evidence_review.get().map(|review| {
                            let excluded = review.selected.excluded_at.is_some();
                            let action = if excluded {
                                CredentialEvidenceAction::Restore
                            } else {
                                CredentialEvidenceAction::Exclude
                            };
                            let candidates = (!review.serial_candidates.is_empty()).then(|| {
                                view! {
                                    <p>"Profiles linked by reported camera serials. A link is not proof of shared ownership. Review each profile separately."</p>
                                    <ul>
                                        {review.serial_candidates.into_iter().map(|candidate| {
                                            let credential = candidate.credential.as_str().to_owned();
                                            let name = evidence_profile_name(&candidate);
                                            let state = if candidate.excluded_at.is_some() { "excluded" } else { "eligible" };
                                            view! {
                                                <li><button type="button" disabled=move || busy.get()
                                                    on:click=move |_| review_evidence(credential.clone())>{format!("{name} ({state})")}</button></li>
                                            }
                                        }).collect_view()}
                                    </ul>
                                }
                            });
                            view! {
                                <p>{format!("{}: {}", evidence_profile_name(&review.selected), if excluded { "evidence excluded" } else { "evidence eligible" })}</p>
                                {candidates}
                                <label for="mod-evidence-reason">"Reason"
                                    <input id="mod-evidence-reason" type="text"
                                        prop:value=move || evidence_reason.get()
                                        disabled=move || busy.get()
                                        on:input=move |event| evidence_reason.set(event_target_value(&event))/>
                                </label>
                                <div class="field-row">
                                    <button type="button" disabled=move || busy.get()
                                        on:click=move |_| moderate_evidence(action)>
                                        {if excluded { "Restore eligibility" } else { "Exclude evidence" }}
                                    </button>
                                </div>
                            }
                        })}
                        {move || evidence_notice.get().map(|text| view! { <p class="muted" role="status">{text}</p> })}
                    </section>
                    <section aria-labelledby="look-reanchor">
                        <h2 id="look-reanchor">"Re-anchor a Look"</h2>
                        <p class="muted">"Start the cumulative release gate at a released version. The action is logged with its reason."</p>
                        <div class="review-form-grid">
                            <label for="mod-reanchor-slug">"Look slug"
                                <input id="mod-reanchor-slug" type="text" on:input=move |event| reanchor_slug.set(event_target_value(&event))/>
                            </label>
                            <label for="mod-reanchor-version">"Released version"
                                <input id="mod-reanchor-version" type="number" min="1" on:input=move |event| reanchor_version.set(event_target_value(&event))/>
                            </label>
                            <label for="mod-reanchor-reason">"Reason"
                                <input id="mod-reanchor-reason" type="text" on:input=move |event| reanchor_reason.set(event_target_value(&event))/>
                            </label>
                        </div>
                        <div class="field-row">
                            <button type="button" id="mod-reanchor-submit" disabled=move || busy.get() on:click=reanchor_look>"Re-anchor"</button>
                        </div>
                        {move || reanchor_notice.get().map(|text| view! { <p class="muted" role="status">{text}</p> })}
                    </section>
                </div>
            </ui::Disclosure>
        </div>
        <ui::Tabs tabs=tabs() selected=tab_ui>
        <div tabindex="0" aria-label="Proposal queue, use j and k to navigate" hidden=move || tab.get() != ReviewTab::Queue on:keydown=move |event| {
            if event.target().and_then(|target| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(target).ok()).is_some_and(|element| matches!(element.tag_name().as_str(), "INPUT" | "TEXTAREA" | "SELECT")) { return; }
            let direction = match event.key().as_str() { "j" => 1isize, "k" => -1, _ => return };
            if let Load::Ready(items) = queue.get() {
                let items = review_targets(&items, filter.get());
                if items.is_empty() { return; }
                let active = selected_id.get().map(ReviewTarget::Proposal).or_else(|| selected_alert.get());
                let current = items.iter().position(|item| Some(item) == active.as_ref());
                let next = current.map_or(0, |index| (index as isize + direction).clamp(0, items.len() as isize - 1) as usize);
                event.prevent_default();
                activate(items[next].clone());
            }
        }>
        <div class="field-row review-filters">
            <label for="review-filter">"Item type"</label>
            <select id="review-filter" on:change=move |event| filter.set(QueueFilter::parse(&event_target_value(&event)))>
                <option value="" selected=move || filter.get() == QueueFilter::All>"All types"</option>
                {looklab_schema::ProposalKind::ALL.into_iter().map(|kind| view! {
                    <option value=kind.as_str() selected=move || filter.get() == QueueFilter::Proposal(kind)>{move || format!("{} ({})", crate::proposal_form::kind_label(kind), match queue.get() {
                        Load::Ready(items) => items.proposals.iter().filter(|item| item.kind == kind).count(),
                        _ => 0,
                    })}</option>
                }).collect_view()}
                <option value="failed-gates" selected=move || filter.get() == QueueFilter::FailedGates>{move || format!("Release checks ({})", match queue.get() {
                    Load::Ready(items) => items.failed_gates.len(), _ => 0,
                })}</option>
                <option value="fit-holds" selected=move || filter.get() == QueueFilter::FitHolds>{move || format!("Fit not converging ({})", match queue.get() {
                    Load::Ready(items) => items.fit_holds.len(), _ => 0,
                })}</option>
                <option value="shared-cameras" selected=move || filter.get() == QueueFilter::SharedCameras>{move || format!("Shared camera flags ({})", match queue.get() {
                    Load::Ready(items) => items.serial_reuse.len(), _ => 0,
                })}</option>
                <option value="camera-checks" selected=move || filter.get() == QueueFilter::CameraChecks>{move || format!("Camera checks ({})", match queue.get() {
                    Load::Ready(items) => pending_manual_check_count(&items), _ => 0,
                })}</option>
            </select>
            <p class="muted">"Use j and k to move through items."</p>
        </div>
        <div class="review-panes" class:has-selection=move || selected_id.get().is_some() || selected_alert.get().is_some()>
        {move || {
            if ended.get() {
                return view! {
                    <section class="review-session">
                        <p role="alert">"Sign in again to continue reviewing."</p>
                        <button type="button" on:click=move |_| profile.dialog_open.set(true)>"Sign in"</button>
                    </section>
                }.into_any();
            }
            match queue.get() {
                Load::Loading => ui::loading().into_any(),
                Load::Failed(error) => ui::failure(&error).into_any(),
                Load::Ready(queue) if queue.proposals.is_empty() && queue.failed_gates.is_empty() && queue.fit_holds.is_empty() && queue.numerical_blockers.is_empty() && queue.fit_sample_notices.is_empty() && queue.pinned_capture_notices.is_empty() && queue.serial_reuse.is_empty() && pending_manual_check_count(&queue) == 0 => {
                    view! { <p class="muted">"Nothing is waiting for moderation."</p> }.into_any()
                }
                Load::Ready(queue) => {
                    let count = review_targets(&queue, filter.get()).len();
                    let rows = queue.proposals
                        .into_iter()
                        .filter(|item| filter.get().matches(item.kind))
                        .map(|proposal| {
                            let id = proposal.id.clone();
                            let button_id = id.clone();
                            view! {
                                <tr>
                                    <th scope="row">
                                        <a href=crate::base::site_url(&format!("/proposals/{}", id.as_str()))>
                                            {crate::proposal_form::kind_label(proposal.kind)}
                                        </a>
                                    </th>
                                    <td>{crate::proposal_form::menu_summary(proposal.kind, &looklab_schema::ProposalSummary::new(proposal.summary.lines().next().unwrap_or_default())).headline}</td>
                                    <td>{ui::timestamp(proposal.created_at)}</td>
                                    <td>
                                        <button
                                            type="button"
                                            data-proposal=id.as_str().to_owned()
                                            on:click=move |_| review(button_id.clone())
                                        >
                                            "Review"
                                        </button>
                                    </td>
                                </tr>
                            }
                        })
                        .collect_view();
                    view! {
                        <div class="queue-list">
                        <table class="data-table" id="mod-queue">
                            <caption>{format!("{count} items to review")}</caption>
                            <thead>
                                <tr>
                                    <th scope="col">"Kind"</th>
                                    <th scope="col">"Summary"</th>
                                    <th scope="col">"Proposed at"</th>
                                    <th scope="col">"Actions"</th>
                                </tr>
                            </thead>
                            <tbody>{rows}</tbody>
                        </table>
                        <ul class="activity-list" hidden=move || !matches!(filter.get(), QueueFilter::All | QueueFilter::FailedGates)>
                            {queue.failed_gates.into_iter().enumerate().map(|(index, gate)| view! {
                                <li>
                                    <button type="button" on:click=move |_| activate(ReviewTarget::FailedGate(index))>
                                        {format!("Review {} version {} release checks", gate.look, gate.version.get())}
                                    </button>
                                    <small>{ui::timestamp(gate.created_at)}</small>
                                </li>
                            }).collect_view()}
                        </ul>
                        <ul class="activity-list" hidden=move || !matches!(filter.get(), QueueFilter::All | QueueFilter::FitHolds)>
                            {queue.fit_holds.into_iter().enumerate().map(|(index, hold)| view! {
                                <li>
                                    <button type="button" on:click=move |_| activate(ReviewTarget::FitHold(index))>
                                        {format!("Fit not converging: {} after {} batches", hold.look, hold.consecutive)}
                                    </button>
                                    <small>{ui::timestamp(hold.last_attempt)}</small>
                                </li>
                            }).collect_view()}
                        </ul>
                        <ul class="activity-list" hidden=move || !matches!(filter.get(), QueueFilter::All | QueueFilter::SharedCameras)>
                            {queue.serial_reuse.into_iter().enumerate().map(|(index, flag)| view! {
                                <li>
                                    <button type="button" on:click=move |_| activate(ReviewTarget::SerialReuse(index))>
                                        {format!("Review a camera shared by {} profiles", flag.credentials.len())}
                                    </button>
                                    <p>{format!("{} contributions need a check.", flag.contributions.len())}</p>
                                </li>
                            }).collect_view()}
                        </ul>
                        <ul class="activity-list" hidden=move || !matches!(filter.get(), QueueFilter::All | QueueFilter::CameraChecks)>
                            {queue.manual_conflicts.into_iter().enumerate().map(|(index, conflict)| {
                                let title = format!(
                                    "{} {}: {} owners disagree",
                                    conflict.camera.make(),
                                    conflict.camera.model(),
                                    conflict.label
                                );
                                let detail = format!(
                                    "Firmware {} · {}",
                                    conflict.firmware.as_str(),
                                    super::body::reported_options_list(&conflict.options)
                                );
                                view! {
                                    <li>
                                        <button type="button" on:click=move |_| activate(ReviewTarget::ManualConflict(index))>
                                            {title}
                                        </button>
                                        <p>{detail}</p>
                                        <small>{ui::timestamp(conflict.newest_submitted_at)}</small>
                                    </li>
                                }
                            }).collect_view()}
                        </ul>
                        <ul class="activity-list" hidden=move || !matches!(filter.get(), QueueFilter::All | QueueFilter::CameraChecks)>
                            {queue.manual_checks.into_iter().enumerate().map(|(index, check)| {
                                let title = format!(
                                    "{} {}: {}",
                                    check.camera.make(),
                                    check.camera.model(),
                                    check.label
                                );
                                let linkage = match &check.owner_linkage {
                                    ManualOwnerLinkage::Linked => "linked",
                                    ManualOwnerLinkage::Unlinked => "not linked",
                                };
                                let detail = format!(
                                    "Firmware {} · {} · {} · {}",
                                    check.firmware.as_str(),
                                    super::body::finding_text(&check.finding),
                                    manual_check_status_text(&check.status),
                                    linkage
                                );
                                view! {
                                    <li>
                                        <button type="button" on:click=move |_| activate(ReviewTarget::ManualCheck(index))>
                                            {title}
                                        </button>
                                        <p>{detail}</p>
                                        <small>{ui::timestamp(check.submitted_at)}</small>
                                    </li>
                                }
                            }).collect_view()}
                        </ul>
                        {numerical_blockers(queue.numerical_blockers, || (js_sys::Date::now() / 1000.0) as i64, ui::timestamp)}
                        {(!queue.fit_sample_notices.is_empty()).then(|| view! {
                            <section aria-labelledby="fit-sample-notices-heading">
                                <h2 id="fit-sample-notices-heading">"Fit sample exclusions"</h2>
                                <ul class="activity-list">
                                    {queue.fit_sample_notices.into_iter().map(|notice| {
                                        view! { <li>{crate::data::fit_sample_notice_label(&notice)}</li> }
                                    }).collect_view()}
                                </ul>
                            </section>
                        })}
                        {(!queue.pinned_capture_notices.is_empty()).then(|| view! {
                            <section aria-labelledby="pinned-capture-notices-heading">
                                <h2 id="pinned-capture-notices-heading">"Pinned Look capture eligibility"</h2>
                                <ul class="activity-list">
                                    {queue.pinned_capture_notices.into_iter().map(|notice| {
                                        view! { <li>{crate::data::pinned_capture_admin_label(&notice)}</li> }
                                    }).collect_view()}
                                </ul>
                            </section>
                        })}
                        </div>
                    }
                        .into_any()
                }
            }
        }}
        {move || {
            selected
                .get()
                .map(|selected| {
                    let id = selected.proposal.id.clone();
                    let summary = crate::proposal_form::menu_summary(selected.proposal.kind, &selected.proposal.summary);
                    let replacement = selected.proposal.experimental.then(|| selected.payload.clone());
                    view! {
                        <section aria-labelledby="mod-proposal">
                            <button type="button" class="review-back" on:click=move |_| { selected_id.set(None); selected_proposal.set(None); }>"Back to queue"</button>
                            <h2 id="mod-proposal">{summary.headline.clone()}</h2>
                            <p class="muted">
                                {format!(
                                    "{} · {} evidence item(s)",
                                    crate::proposal_form::kind_label(selected.proposal.kind),
                                    selected.proposal.evidence.len(),
                                )}
                            </p>
                            {selected.proposal.experimental.then(|| view! {
                                <p>"Experimental. This change is already in use."</p>
                            })}
                            <h3 hidden=summary.details.is_empty()>"What changes"</h3>
                            <ul>{summary.details.iter().map(|detail| view! { <li>{detail.clone()}</li> }).collect_view()}</ul>
                            <h3>"Evidence"</h3>
                            <ul>{selected.proposal.evidence.iter().map(|item| view! { <li>{super::proposal::describe(item)}</li> }).collect_view()}</ul>
                            <ui::Disclosure summary="Technical details".to_owned()><pre class="json" id="mod-payload">{selected.payload.clone()}</pre></ui::Disclosure>
                            {selected
                                .round_trip
                                .map(|report| {
                                    view! {
                                        <p class="muted">
                                            {format!(
                                                "Round-trip report: {} probes, {} clipped target(s), {}.",
                                                report.probes,
                                                report.target_clipped,
                                                if report.flagged { "flagged" } else { "clean" },
                                            )}
                                        </p>
                                    }
                                })}
                            <h3>"Thread"</h3>
                            <ul id="mod-thread">
                                {selected
                                    .thread
                                    .iter()
                                    .map(|entry| {
                                        let author = match entry.author {
                                            data::MessageAuthor::Proposer => "Proposer",
                                            data::MessageAuthor::Moderator => "Moderator",
                                        };
                                        view! {
                                            <li>
                                                <strong>{author}</strong>
                                                {format!(": {}", entry.body)}
                                            </li>
                                        }
                                    })
                                    .collect_view()}
                            </ul>
                            <label for="mod-message">"Message to the proposer"</label>
                            <textarea
                                id="mod-message"
                                rows="3"
                                cols="50"
                                prop:value=move || message.get()
                                on:input=move |event| message.set(event_target_value(&event))
                            ></textarea>
                            <button
                                type="button"
                                id="mod-send-message"
                                disabled=move || busy.get()
                                on:click=send_message
                            >
                                "Send message"
                            </button>
                            <h3>"Decision"</h3>
                            <p>"Choose a decision to review its public record before sending."</p>
                            <div class="field-row">
                                <button
                                    type="button"
                                    id="mod-approve"
                                    disabled=move || busy.get()
                                    on:click=move |_| { correction.set(None); pending_decision.set(Decision::Approve); dialog.set(true); }
                                >
                                    "Approve"
                                </button>
                                <button
                                    type="button"
                                    id="mod-reject"
                                    disabled=move || busy.get()
                                    on:click=move |_| { correction.set(None); pending_decision.set(Decision::Reject); dialog.set(true); }
                                >
                                    "Reject"
                                </button>
                                <button
                                    type="button"
                                    id="mod-request-info"
                                    disabled=move || busy.get()
                                    on:click=move |_| { correction.set(None); pending_decision.set(Decision::RequestInfo); dialog.set(true); }
                                >
                                    "Request info"
                                </button>
                                {replacement.map(|payload| {
                                    view! {
                                        <button type="button" disabled=move || busy.get()
                                            on:click=move |_| {
                                                correction.set(Some(payload.clone()));
                                                pending_decision.set(Decision::Approve);
                                                dialog.set(true);
                                            }>"Correct and approve"</button>
                                    }
                                })}
                            </div>
                            <p class="muted">{format!("Proposal {}", id.as_str())}</p>
                        </section>
                    }
                })
        }}
        {move || queue.with(|state| {
            let Load::Ready(queue) = state else { return ().into_any(); };
            match selected_alert.get() {
                Some(ReviewTarget::FailedGate(index)) => queue.failed_gates.get(index).map(|gate| {
                    let report = serde_json::to_string_pretty(&gate.report).unwrap_or_default();
                    view! {
                        <section>
                            <button type="button" class="review-back" on:click=move |_| selected_alert.set(None)>"Back to queue"</button>
                            <h2>{format!("{} needs a release check", gate.look)}</h2>
                            <p>{format!("Version {} has not passed its release checks. It has not been published.", gate.version.get())}</p>
                            <h3>"Evidence"</h3>
                            <ul>{gate.report.violations.iter().map(|violation| view! {
                                <li>{violation_summary(violation)}</li>
                            }).collect_view()}</ul>
                            {[
                                ("Previous version", &gate.report.root_previous),
                                ("Anchor version", &gate.report.root_anchor),
                            ].into_iter().filter_map(|(label, report)| {
                                let summary = root_context_summary(report.as_ref()?)?;
                                Some(view! { <p><strong>{label}</strong> ": " {summary}</p> })
                            }).collect_view()}
                            <ui::Disclosure summary="Technical details".to_owned()>
                                <pre class="json">{report}</pre>
                            </ui::Disclosure>
                            <p>"Resolve the reported checks before publishing this version. Worker-generated release exceptions appear as proposals in this queue."</p>
                        </section>
                    }.into_any()
                }).unwrap_or_else(|| ().into_any()),
                Some(ReviewTarget::FitHold(index)) => queue.fit_holds.get(index).map(|hold| {
                    let diagnostics = serde_json::to_string_pretty(&hold.diagnostics).unwrap_or_default();
                    view! {
                        <section>
                            <button type="button" class="review-back" on:click=move |_| selected_alert.set(None)>"Back to queue"</button>
                            <h2>"Fit not converging"</h2>
                            <p>{format!("{} has not converged in {} consecutive batches. Nothing was published for those batches.", hold.look, hold.consecutive)}</p>
                            <p class="muted">{ui::timestamp(hold.first_attempt)}" to "{ui::timestamp(hold.last_attempt)}</p>
                            <h3>"Last diagnostics"</h3>
                            <pre class="json">{diagnostics}</pre>
                            <p>"The worker keeps resuming from the last state. This item resolves on the next published version."</p>
                        </section>
                    }.into_any()
                }).unwrap_or_else(|| ().into_any()),
                Some(ReviewTarget::SerialReuse(index)) => queue.serial_reuse.get(index).map(|flag| view! {
                    <section>
                        <button type="button" class="review-back" on:click=move |_| selected_alert.set(None)>"Back to queue"</button>
                        <h2>"One camera, several profiles"</h2>
                        <p>"These profiles shared files from the same camera. Check the evidence before changing trust or reference data."</p>
                        <h3>"Profiles"</h3>
                        <ul>{flag.credentials.iter().map(|id| view! { <li>{id.to_string()}</li> }).collect_view()}</ul>
                        <h3>"Contributions"</h3>
                        <ul>{flag.contributions.iter().map(|id| view! { <li>{id.to_string()}</li> }).collect_view()}</ul>
                        <p>"Sharing a camera is not evidence of misuse. No trust change happens automatically."</p>
                    </section>
                }.into_any()).unwrap_or_else(|| ().into_any()),
                Some(ReviewTarget::ManualConflict(index)) => queue.manual_conflicts.get(index).map(|conflict| {
                    let camera_path = format!(
                        "/cameras/{}?control={}#manual-moderation",
                        conflict.camera.as_str(),
                        conflict.control.as_str()
                    );
                    let definition = conflict.definition_digest.to_string();
                    let options = super::body::reported_options_list(&conflict.options);
                    view! {
                        <section>
                            <button type="button" class="review-back" on:click=move |_| selected_alert.set(None)>"Back to queue"</button>
                            <h2>{format!("{} {}: {}", conflict.camera.make(), conflict.camera.model(), conflict.label)}</h2>
                            <p class="muted"><code>{conflict.control.as_str()}</code></p>
                            <dl class="manual-check-detail">
                                <dt>"Firmware"</dt>
                                <dd>{conflict.firmware.as_str().to_owned()}</dd>
                                <dt>"Reported options"</dt>
                                <dd>{options}</dd>
                                <dt>"Definition digest"</dt>
                                <dd><code>{definition}</code></dd>
                                <dt>"Newest report"</dt>
                                <dd>{ui::timestamp(conflict.newest_submitted_at)}</dd>
                            </dl>
                            <p>"No option takes precedence. A moderator decision with cited evidence for this firmware scope resolves the conflict; reports that agree create no review item."</p>
                            <p><A href=crate::base::site_url(&camera_path)>"Open this control's camera review"</A></p>
                        </section>
                    }
                }.into_any()).unwrap_or_else(|| ().into_any()),
                Some(ReviewTarget::ManualCheck(index)) => queue.manual_checks.get(index).map(|check| {
                    let camera_path = format!(
                        "/cameras/{}?control={}#manual-moderation",
                        check.camera.as_str(),
                        check.control.as_str()
                    );
                    let definition = check.definition_digest.to_string();
                    let linkage = match &check.owner_linkage {
                        ManualOwnerLinkage::Linked => {
                            "Linked to this camera by a photo contribution."
                        }
                        ManualOwnerLinkage::Unlinked => {
                            "No photo contribution links this profile to the camera."
                        }
                    };
                    view! {
                        <section>
                            <button type="button" class="review-back" on:click=move |_| selected_alert.set(None)>"Back to queue"</button>
                            <h2>{format!("{} {}: {}", check.camera.make(), check.camera.model(), check.label)}</h2>
                            <p class="muted"><code>{check.control.as_str()}</code></p>
                            <dl class="manual-check-detail">
                                <dt>"Firmware"</dt>
                                <dd>{check.firmware.as_str().to_owned()}</dd>
                                <dt>"Submitted finding"</dt>
                                <dd>{super::body::finding_text(&check.finding)}</dd>
                                <dt>"Review status"</dt>
                                <dd>{manual_check_status_text(&check.status)}</dd>
                                <dt>"Submission"</dt>
                                <dd>"One profile's newest active check for this control and firmware."</dd>
                                <dt>"Owner linkage"</dt>
                                <dd>{linkage}</dd>
                                <dt>"Submitted definition digest"</dt>
                                <dd><code>{definition}</code></dd>
                                <dt>"Submitted"</dt>
                                <dd>{ui::timestamp(check.submitted_at)}</dd>
                            </dl>
                            <p class="muted">"A moderator decision cites evidence for this control. It does not change the schema or enable RAW decoding or fitting."</p>
                            <p><A href=crate::base::site_url(&camera_path)>"Open this control's camera review"</A></p>
                        </section>
                    }
                }.into_any()).unwrap_or_else(|| ().into_any()),
                _ => ().into_any(),
            }
        })}
        </div></div>
        <div hidden=move || tab.get() != ReviewTab::Endorsements>
            <h2>"Endorsement nominations"</h2>
            <p>"These contributors have accepted work for a trusted member to review."</p>
            <p class="muted" hidden=can_moderate>"Nominations are available to profiles with review queue access. You can review a contributor by internal ID below."</p>
            {move || queue.with(|state| match state {
                Load::Ready(queue) => view! {
                    <ul class="activity-list">{queue.nominations.iter().map(|nomination| view! {
                        <li>
                            <strong>{nomination.display_handle.as_ref().map(|handle| handle.as_str().to_owned()).unwrap_or_else(|| "A contributor".to_owned())}</strong>
                            <p>{format!("{} accepted contributions", nomination.accepted_contributions.get())}</p>
                            <small>{nomination.credential.to_string()}</small>
                        </li>
                    }).collect_view()}</ul>
                    {queue.nominations.is_empty().then(|| view! {
                        <p class="muted">"No contributors are waiting for an endorsement review."</p>
                    })}
                }.into_any(),
                _ => ().into_any(),
            })}
            <actions::TrustActions seeder=true admin=false/>
            <super::log::PublicList endorsements=true/>
        </div>
        <div hidden=move || tab.get() != ReviewTab::Grants>
            <actions::TrustActions seeder=false admin=true/>
            <super::log::PublicList endorsements=false/>
        </div>
        <div hidden=move || tab.get() != ReviewTab::Log>
            <a href=crate::base::site_url("/community/log")>"Open the public audit log"</a>
        </div>
        </ui::Tabs>
        <ui::Dialog title="Review your decision".to_owned() open=dialog>
            <label for="mod-template">"Common reasons"</label>
            <select id="mod-template" on:change=move |event| reason.set(event_target_value(&event))>
                <option value="">"Choose a reason or write your own"</option>
                {move || {
                    let presets = match pending_decision.get() {
                        Decision::Approve => [
                            "The supplied evidence supports this change.",
                            "The schema matches the documented camera controls.",
                        ],
                        Decision::Reject => [
                            "The proposed change does not match the supplied evidence.",
                            "The proposed change is outside the supported scope.",
                        ],
                        Decision::RequestInfo => [
                            "Please provide evidence supporting the proposed change.",
                            "Please clarify the controls and firmware this change applies to.",
                        ],
                    };
                    presets.into_iter().map(|text| view! { <option>{text}</option> }).collect_view()
                }}
            </select>
            <label for="mod-reason">"Reason (required)"</label>
            <textarea id="mod-reason" rows="3" prop:value=move || reason.get()
                on:input=move |event| reason.set(event_target_value(&event))></textarea>
            {move || correction.with(Option::is_some).then(|| view! {
                <label for="mod-correction">"Corrected YAML"</label>
                <textarea id="mod-correction" rows="10"
                    prop:value=move || correction.get().unwrap_or_default()
                    on:input=move |event| correction.set(Some(event_target_value(&event)))></textarea>
            })}
            <h3>"Public audit-log preview"</h3>
            <p id="mod-log-preview">{move || format!("Moderator {} proposal {}: {}", match pending_decision.get() {
                Decision::Approve => "approved",
                Decision::Reject => "rejected",
                Decision::RequestInfo => "requested information on",
            }, selected_id.get().map(|id| id.as_str().to_owned()).unwrap_or_default(), reason.get())}</p>
            <button type="button" id="mod-confirm-decision" disabled=move || busy.get() || reason.get().trim().is_empty()
                || correction.with(|value| value.as_ref().is_some_and(|text| text.trim().is_empty()))
                on:click=move |_| decide(pending_decision.get())>"Submit decision"</button>
        </ui::Dialog>
        {move || {
            receipt
                .get()
                .map(|receipt| {
                    let version = receipt
                        .snapshot
                        .as_ref()
                        .map(|snapshot| snapshot.version.to_string())
                        .unwrap_or_default();
                    let text = match &receipt.snapshot {
                        Some(snapshot) => format!(
                            "Decision recorded. Snapshot v{} with {} file(s), content hash {}.",
                            snapshot.version, snapshot.files, snapshot.content_hash
                        ),
                        None => "Decision recorded. This proposal kind publishes no snapshot.".to_owned(),
                    };
                    view! {
                        <p
                            id="mod-decision"
                            class="valid"
                            role="status"
                            data-snapshot-version=version
                        >
                            {text}
                        </p>
                    }
                })
        }}
        </Show>
        </div>
    }
}

fn numerical_blockers(
    blockers: Vec<NumericalBlocker>,
    now: impl FnOnce() -> i64,
    timestamp: impl Fn(i64) -> String,
) -> impl IntoView {
    numerical_blocker_rows(blockers, now, timestamp).map(|rows| {
        view! {
            <section aria-labelledby="numerical-blockers-heading">
                <h2 id="numerical-blockers-heading">"Numerical blockers"</h2>
                <ul class="activity-list">
                    {rows.map(|row| {
                        let datetime = row.absolute.clone();
                        view! {
                            <li>
                                <strong>{row.kind_label}</strong>
                                {row.camera.map(|camera| view! { <p>{camera}</p> })}
                                {row.look.map(|look| view! { <p>{look}</p> })}
                                <p>"Scope: " <code>{row.scope}</code></p>
                                <p>"Input digest: " <code>{row.input_digest}</code></p>
                                {if let Some((block, certificate)) = row.failure {
                                    view! { <p>{block}</p><p>{certificate}</p> }.into_any()
                                } else {
                                    view! { <p>"Failing block and certificate not recorded."</p> }.into_any()
                                }}
                                {row.no_proposal.map(|detail| view! { <p>{detail}</p> })}
                                <h3>"Evidence added since the last certified or published version"</h3>
                                {if row.added_evidence.is_empty() {
                                    view! { <p>"None recorded."</p> }.into_any()
                                } else {
                                    view! { <ul>{row.added_evidence.into_iter().map(|evidence| view! { <li>{evidence}</li> }).collect_view()}</ul> }.into_any()
                                }}
                                <small>"Blocked " <time datetime=datetime>{row.relative} " (" {row.absolute} ")"</time></small>
                                <p>{row.message}</p>
                            </li>
                        }
                    }).collect_view()}
                </ul>
            </section>
        }
    })
}

struct NumericalBlockerRow {
    kind_label: &'static str,
    camera: Option<String>,
    look: Option<String>,
    scope: String,
    input_digest: String,
    failure: Option<(String, String)>,
    no_proposal: Option<String>,
    added_evidence: Vec<String>,
    relative: String,
    absolute: String,
    message: String,
}

fn numerical_blocker_rows(
    blockers: Vec<NumericalBlocker>,
    now: impl FnOnce() -> i64,
    timestamp: impl Fn(i64) -> String,
) -> Option<impl Iterator<Item = NumericalBlockerRow>> {
    (!blockers.is_empty()).then(|| {
        let now = now();
        blockers.into_iter().map(move |blocker| {
            let blocked_at = blocker.blocked_at.unix_seconds();
            NumericalBlockerRow {
                kind_label: match blocker.kind {
                    NumericalBlockerKind::Calibration => "Calibration",
                    NumericalBlockerKind::Family => "Look family",
                },
                camera: blocker.body.map(|body| format!("Camera: {body}")),
                look: blocker.look.map(|look| format!("Look: {look}")),
                scope: blocker.scope.into_inner(),
                input_digest: blocker.input_digest.to_hex(),
                no_proposal: blocker.failure.as_ref().and_then(|failure| {
                    failure.no_proposal.map(|diagnostic| {
                        format!(
                            "No proposal: joint component {}, sweep {} stalled with zero trial evaluations; {}.",
                            diagnostic.component,
                            diagnostic.sweep,
                            diagnostic.reason.label()
                        )
                    })
                }),
                failure: blocker.failure.map(|failure| {
                    use looklab_schema::{NumericalBlock, StationarityCertificate};
                    let block = match failure.block {
                        NumericalBlock::Body(body) => format!("Failing block: camera {body}"),
                        NumericalBlock::Family(family) => format!("Failing block: Look {family}"),
                        NumericalBlock::Joint => "Failing block: joint component".to_owned(),
                    };
                    let report = failure.report;
                    let (termination, lower, upper) = match report.certificate {
                        StationarityCertificate::CertifiedStationary { upper } => {
                            ("certified stationary", None, Some(upper))
                        }
                        StationarityCertificate::CertifiedNonstationary { lower } => {
                            ("certified nonstationary", Some(lower), None)
                        }
                        StationarityCertificate::Unresolved { termination } => {
                            (termination.label(), None, None)
                        }
                    };
                    let (lower, upper) = report.bounds.map_or((lower, upper), |bounds| {
                        (Some(bounds.lower), Some(bounds.upper))
                    });
                    let display_bound = |bound: Option<looklab_schema::Nats>| {
                        bound.map_or_else(|| "unavailable".into(), |value| value.get().to_string())
                    };
                    (
                        block,
                        format!(
                            "Certificate: {termination}; lower {} nats, upper {} nats",
                            display_bound(lower),
                            display_bound(upper)
                        ),
                    )
                }),
                added_evidence: blocker
                    .added_evidence
                    .into_iter()
                    .map(|evidence| {
                        format!(
                            "{} · {} · {}",
                            evidence.id,
                            evidence.body,
                            timestamp(evidence.uploaded_at)
                        )
                    })
                    .collect(),
                relative: time_blocked(now.saturating_sub(blocked_at)),
                absolute: timestamp(blocked_at),
                message: blocker.message,
            }
        })
    })
}

fn time_blocked(elapsed_seconds: i64) -> String {
    let (count, unit) = match elapsed_seconds {
        ..60 => return "just now".to_owned(),
        60..3_600 => (elapsed_seconds / 60, "minute"),
        3_600..86_400 => (elapsed_seconds / 3_600, "hour"),
        _ => (elapsed_seconds / 86_400, "day"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural} ago")
}

fn review_targets(queue: &ReviewQueue, filter: QueueFilter) -> Vec<ReviewTarget> {
    let mut targets: Vec<_> = queue
        .proposals
        .iter()
        .filter(|proposal| filter.matches(proposal.kind))
        .map(|proposal| ReviewTarget::Proposal(proposal.id.clone()))
        .collect();
    if matches!(filter, QueueFilter::All | QueueFilter::FailedGates) {
        targets.extend((0..queue.failed_gates.len()).map(ReviewTarget::FailedGate));
    }
    if matches!(filter, QueueFilter::All | QueueFilter::FitHolds) {
        targets.extend((0..queue.fit_holds.len()).map(ReviewTarget::FitHold));
    }
    if matches!(filter, QueueFilter::All | QueueFilter::SharedCameras) {
        targets.extend((0..queue.serial_reuse.len()).map(ReviewTarget::SerialReuse));
    }
    if matches!(filter, QueueFilter::All | QueueFilter::CameraChecks) {
        targets.extend((0..queue.manual_conflicts.len()).map(ReviewTarget::ManualConflict));
    }
    targets
}

fn pending_manual_check_count(queue: &ReviewQueue) -> usize {
    queue.manual_conflicts.len()
}

fn manual_check_status_text(status: &ManualCheckReviewStatus) -> &'static str {
    match status {
        ManualCheckReviewStatus::Counted => "counted toward agreement",
        ManualCheckReviewStatus::Conflicted => "part of a disagreement",
        ManualCheckReviewStatus::StaleDefinition => "older control definition",
        ManualCheckReviewStatus::Reviewed => "reviewed by moderator evidence",
    }
}

fn root_context_summary(report: &looklab_trust::RootGateReport) -> Option<String> {
    use looklab_trust::RootComparisonStatus;
    let context = report.context.as_ref()?;
    Some(match context.status {
        RootComparisonStatus::Pass => format!(
            "Reference check passed ({} complete probes).",
            context.complete_probes
        ),
        RootComparisonStatus::Fail => format!(
            "Reference check failed ({} complete probes).",
            context.complete_probes
        ),
        RootComparisonStatus::NoAdmittedRoots => {
            "Not applicable: no admitted reference roots.".to_owned()
        }
        RootComparisonStatus::NoReference => "Not applicable: no reference version.".to_owned(),
        RootComparisonStatus::Insufficient => format!(
            "Insufficient reference context: {} required roots, {} of {} cases comparable, {} complete probes.",
            context.required_roots,
            context.comparable_cases,
            context.cases,
            context.complete_probes
        ),
    })
}

fn violation_summary(violation: &looklab_trust::Violation) -> &'static str {
    use looklab_trust::Violation;
    match violation {
        Violation::DuplicateProbe { .. } => "A measurement appears more than once.",
        Violation::MissingProbe { .. } => "A required measurement is missing.",
        Violation::InvalidOriginUncertainty { .. } => "Exposure reference uncertainty is invalid.",
        Violation::RootMedian { .. } | Violation::RootP95 { .. } => {
            "The fit moved too far from the reference photos."
        }
        Violation::RootContextInsufficient { .. } => {
            "Required reference context or comparison data is incomplete."
        }
        Violation::OverCeiling { .. }
        | Violation::OverBound { .. }
        | Violation::TooManyOverBound { .. }
        | Violation::P95Ratio { .. } => "The look changed more than the release limits allow.",
        Violation::PreClipOverCeiling { .. } => {
            "Brightness changed more than the release limits allow."
        }
        Violation::HueOverCeiling { .. } => "Hue changed more than the release limits allow.",
        Violation::SupportedToUnsupported { .. } => {
            "A previously measured region is no longer supported."
        }
    }
}

fn evidence_profile_name(profile: &data::CredentialEvidenceStatus) -> String {
    match &profile.display_handle {
        Some(handle) => format!("{handle} ({})", profile.credential),
        None => profile.credential.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_non_applicability_and_insufficiency_are_not_displayed_as_passes() {
        use looklab_trust::{RootComparisonStatus as Status, RootContextReport};
        let mut report: looklab_trust::RootGateReport = serde_json::from_value(serde_json::json!({
            "reference": "previous", "probes": 0, "median": 0.0, "median_reference": 0.0,
            "median_allowance": 0.3, "p95": 0.0, "p95_reference": 0.0,
            "p95_allowance": 0.5, "pass": true
        }))
        .unwrap();
        assert!(root_context_summary(&report).is_none()); // legacy
        report.context = Some(RootContextReport {
            method: "family-root/2-bound-context".into(),
            inventory_revision: 1,
            decision_id: None,
            status: Status::NoAdmittedRoots,
            required_roots: 0,
            cases: 0,
            comparable_cases: 0,
            complete_probes: 0,
        });
        assert!(
            root_context_summary(&report)
                .unwrap()
                .contains("no admitted")
        );
        report.context.as_mut().unwrap().status = Status::NoReference;
        assert!(
            root_context_summary(&report)
                .unwrap()
                .contains("no reference version")
        );
        let context = report.context.as_mut().unwrap();
        context.status = Status::Insufficient;
        context.required_roots = 1;
        context.cases = 3;
        context.comparable_cases = 2;
        assert!(
            root_context_summary(&report)
                .unwrap()
                .contains("2 of 3 cases comparable")
        );
    }

    #[test]
    fn queue_lists_blockers_with_their_subjects_and_times() {
        let queue: ReviewQueue = serde_json::from_str(
            r#"{"proposals":[],"numerical_blockers":[
                {"kind":"calibration","scope":"calibration-scope","body":"fujifilm/x-t5","look":null,"blocked_at":1700000000,"input_digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","failure":null,"added_evidence":[],"message":"Calibration has not finished."},
                {"kind":"family","scope":"classic-chrome-family","body":null,"look":"classic-chrome","blocked_at":1700002700,"input_digest":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","failure":{"block":{"family":"classic-chrome"},"report":{"origin":"FinalStage","certificate":{"Unresolved":{"termination":"BoundNotDecisive"}},"work":null,"bounds":{"lower":0.0005,"upper":0.002}}},"added_evidence":[{"id":"new-upload","body":"fujifilm/x-t5","uploaded_at":1700000000}],"message":"The Look fit has not finished."},
                {"kind":"family","scope":"another-family","body":null,"look":null,"blocked_at":1700002700,"input_digest":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","failure":{"block":"joint","report":{"origin":"FinalStage","certificate":{"Unresolved":{"termination":"BoundNotDecisive"}},"work":null,"bounds":{"lower":0.0005,"upper":0.002}},"no_proposal":{"component":0,"sweep":8,"reason":"no_eligible_candidate"}},"added_evidence":[],"message":"The Look fit has not finished."}
            ]}"#,
        )
        .unwrap();
        let mut rows = numerical_blocker_rows(
            queue.numerical_blockers,
            || 1_700_003_600,
            |seconds| match seconds {
                1_700_000_000 => "2023-11-14T22:13:20.000Z".to_owned(),
                1_700_002_700 => "2023-11-14T22:58:20.000Z".to_owned(),
                _ => panic!("unexpected timestamp: {seconds}"),
            },
        )
        .unwrap();
        let calibration = rows.next().unwrap();
        assert_eq!(calibration.kind_label, "Calibration");
        assert_eq!(calibration.camera.as_deref(), Some("Camera: fujifilm/x-t5"));
        assert_eq!(calibration.look, None);
        assert_eq!(calibration.scope, "calibration-scope");
        assert_eq!(calibration.relative, "1 hour ago");
        assert_eq!(calibration.absolute, "2023-11-14T22:13:20.000Z");
        assert_eq!(calibration.message, "Calibration has not finished.");
        assert_eq!(calibration.no_proposal, None);
        let family = rows.next().unwrap();
        assert_eq!(family.kind_label, "Look family");
        assert_eq!(family.camera, None);
        assert_eq!(family.look.as_deref(), Some("Look: classic-chrome"));
        assert_eq!(family.scope, "classic-chrome-family");
        assert_eq!(family.relative, "15 minutes ago");
        assert_eq!(family.absolute, "2023-11-14T22:58:20.000Z");
        assert_eq!(family.message, "The Look fit has not finished.");
        assert_eq!(family.input_digest, "b".repeat(64));
        assert_eq!(
            family.failure.as_ref().unwrap().0,
            "Failing block: Look classic-chrome"
        );
        assert_eq!(
            family.failure.as_ref().unwrap().1,
            "Certificate: bound-not-decisive; lower 0.0005 nats, upper 0.002 nats"
        );
        assert_eq!(family.no_proposal, None);
        assert_eq!(
            family.added_evidence,
            ["new-upload · fujifilm/x-t5 · 2023-11-14T22:13:20.000Z"]
        );
        let joint = rows.next().unwrap();
        assert_eq!(
            joint.failure.as_ref().unwrap().0,
            "Failing block: joint component"
        );
        assert_eq!(
            joint.failure.as_ref().unwrap().1,
            family.failure.as_ref().unwrap().1
        );
        assert_eq!(
            joint.no_proposal.as_deref(),
            Some(
                "No proposal: joint component 0, sweep 8 stalled with zero trial evaluations; neither step model supplied an eligible candidate."
            )
        );
        assert!(rows.next().is_none());
    }

    #[test]
    fn empty_blocker_list_has_no_section() {
        assert!(numerical_blocker_rows(Vec::new(), || 1_700_003_600, |_| String::new()).is_none());
    }
}
