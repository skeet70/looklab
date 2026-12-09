// SPDX-License-Identifier: AGPL-3.0-or-later

use leptos::prelude::*;
use leptos::task::spawn_local;
use looklab_trust::{EvidenceRef, Grant, Scope, ScopeRule};
use looklab_upload::{BodyId, LookSlug, RequestDomain, SessionSignature};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct RecordedAction {}

#[derive(Deserialize)]
struct RecordedRootAction {
    status: RootAdmissionStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RootAdmissionStatus {
    Admitted,
    AwaitingContext,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RootPreparationStatus {
    Legacy,
    Ready,
    AwaitingContext,
}

#[derive(Clone, Deserialize)]
struct RootContextPreparation {
    contribution_id: String,
    scope: Scope,
    status: RootPreparationStatus,
    digest: Option<String>,
    case_count: usize,
    reason: Option<String>,
    pending: bool,
}

#[derive(Serialize)]
struct PrepareRootContext<'a> {
    nonce: &'a str,
    session_signature: SessionSignature,
    contribution_id: &'a ContributionId,
    scope: &'a Scope,
}

async fn prepare_root_context(
    contribution_id: &ContributionId,
    scope: &Scope,
) -> Result<RootContextPreparation, String> {
    let scope_bytes = serde_json::to_vec(scope).map_err(|error| error.to_string())?;
    let binding = bind(&[contribution_id.0.as_bytes(), &scope_bytes]);
    let signed = webauthn::authorized_json(RequestDomain::PrepareRootContext, &binding).await?;
    let request = PrepareRootContext {
        nonce: &signed.nonce,
        session_signature: signed.session_signature,
        contribution_id,
        scope,
    };
    let response = signed
        .post(&api_url("/api/seeder/root-context"), &request)
        .await?
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.ok() {
        return Err(format!(
            "Reference context could not be checked (HTTP {}). Check your role, scope and contribution.",
            response.status()
        ));
    }
    let preparation: RootContextPreparation =
        response.json().await.map_err(|error| error.to_string())?;
    if preparation.contribution_id != contribution_id.0 || preparation.scope != *scope {
        return Err(
            "The prepared context does not match the exact contribution and scope.".to_owned(),
        );
    }
    Ok(preparation)
}

async fn pending_roots() -> Result<Vec<RootContextPreparation>, String> {
    let response = webauthn::signed_get("/api/seeder/pending-roots", RequestDomain::PendingRoots)
        .await?
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.ok() {
        return Err(format!(
            "Pending proposals could not be loaded (HTTP {}).",
            response.status()
        ));
    }
    response.json().await.map_err(|error| error.to_string())
}
use crate::base::api_url;
use crate::{data, session::use_session, ui, webauthn};

macro_rules! internal_id {
    ($name:ident) => {
        #[derive(Clone, Serialize)]
        #[serde(transparent)]
        struct $name(String);
        impl $name {
            fn parse(value: &str) -> Result<Self, String> {
                let value = value.trim();
                if value.len() != 36 || !value.bytes().enumerate().all(|(index, byte)| {
                    if matches!(index, 8 | 13 | 18 | 23) { byte == b'-' } else { byte.is_ascii_hexdigit() }
                }) {
                    return Err("Enter the internal ID in UUID form, copied from the review queue or public list.".to_owned());
                }
                Ok(Self(value.to_ascii_lowercase()))
            }
        }
    };
}
internal_id!(SubjectId);
internal_id!(ContributionId);
internal_id!(RootAdmissionId);

#[derive(Clone, Serialize)]
#[serde(transparent)]
struct Reason(String);

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActionKind {
    Endorse,
    RevokeEndorsement,
    AdmitRoot,
    RevokeRoot,
    Grant,
    RevokeGrant,
}

impl ActionKind {
    fn label(self) -> &'static str {
        match self {
            Self::Endorse => "Endorse a contributor",
            Self::RevokeEndorsement => "Revoke an endorsement",
            Self::AdmitRoot => "Admit reference data",
            Self::RevokeRoot => "Revoke reference data",
            Self::Grant => "Grant a role or seeder tier",
            Self::RevokeGrant => "Revoke a role or seeder tier",
        }
    }
    fn key(self) -> &'static str {
        match self {
            Self::Endorse => "endorse",
            Self::RevokeEndorsement => "revoke-endorsement",
            Self::AdmitRoot => "admit-root",
            Self::RevokeRoot => "revoke-root",
            Self::Grant => "grant",
            Self::RevokeGrant => "revoke-grant",
        }
    }
    fn parse(value: &str) -> Option<Self> {
        [
            Self::Endorse,
            Self::RevokeEndorsement,
            Self::AdmitRoot,
            Self::RevokeRoot,
            Self::Grant,
            Self::RevokeGrant,
        ]
        .into_iter()
        .find(|action| action.key() == value)
    }
    fn allowed(self, seeder: bool, admin: bool) -> bool {
        match self {
            Self::Endorse | Self::AdmitRoot => seeder,
            Self::RevokeEndorsement | Self::RevokeRoot => seeder || admin,
            Self::Grant | Self::RevokeGrant => admin,
        }
    }
    fn scoped(self) -> bool {
        matches!(self, Self::Endorse | Self::AdmitRoot | Self::Grant)
    }
    fn domain(self) -> RequestDomain {
        match self {
            Self::Endorse => RequestDomain::Endorse,
            Self::RevokeEndorsement => RequestDomain::RevokeEndorsement,
            Self::AdmitRoot => RequestDomain::AdmitRoot,
            Self::RevokeRoot => RequestDomain::RevokeRoot,
            Self::Grant => RequestDomain::Grant,
            Self::RevokeGrant => RequestDomain::RevokeGrant,
        }
    }
    fn path(self) -> &'static str {
        match self {
            Self::Endorse => "/api/seeder/endorse",
            Self::RevokeEndorsement => "/api/seeder/revoke-endorsement",
            Self::AdmitRoot => "/api/seeder/admit-root",
            Self::RevokeRoot => "/api/seeder/revoke-root",
            Self::Grant => "/api/admin/grant",
            Self::RevokeGrant => "/api/admin/revoke-grant",
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(untagged)]
enum ActionBody {
    Endorse {
        subject: SubjectId,
        scope: Scope,
        reason: Reason,
        evidence: Vec<EvidenceRef>,
    },
    RevokeEndorsement {
        subject: SubjectId,
        reason: Reason,
    },
    AdmitRoot {
        contribution_id: ContributionId,
        scope: Scope,
        reason: Reason,
    },
    AdmitRootBound {
        contribution_id: ContributionId,
        scope: Scope,
        reason: Reason,
        binding_digest: Option<String>,
    },
    RevokeRoot {
        root_admission_id: RootAdmissionId,
        reason: Reason,
    },
    Grant {
        subject: SubjectId,
        grant: Grant,
        scope: Option<Scope>,
        reason: Reason,
    },
    RevokeGrant {
        subject: SubjectId,
        grant: Grant,
        reason: Reason,
    },
}

fn grant_key(grant: Grant) -> &'static str {
    match grant {
        Grant::Seeder => "seeder",
        Grant::Moderator => "moderator",
        Grant::Admin => "admin",
    }
}

const MAX_EVIDENCE_REFS: usize = 20;

fn evidence_refs(text: &str) -> Result<Vec<EvidenceRef>, String> {
    let mut refs = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let reference = normalize_evidence(line)?;
        if seen.insert(reference.clone()) {
            refs.push(EvidenceRef::new(reference));
        }
    }
    if refs.len() > MAX_EVIDENCE_REFS {
        return Err(format!(
            "Use at most {MAX_EVIDENCE_REFS} evidence references."
        ));
    }
    Ok(refs)
}

fn normalize_evidence(line: &str) -> Result<String, String> {
    for prefix in ["contribution:", "image:"] {
        if let Some(id) = line.strip_prefix(prefix) {
            return uuid::Uuid::parse_str(id)
                .map(|id| format!("{prefix}{}", id.hyphenated()))
                .map_err(|_| format!("{line}: expected {prefix}<uuid>"));
        }
    }
    if let Ok(id) = uuid::Uuid::parse_str(line) {
        return Ok(id.hyphenated().to_string());
    }
    Ok(line.to_owned())
}

fn bind(parts: &[&[u8]]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(parts.iter().map(|part| 8 + part.len()).sum());
    for part in parts {
        bytes.extend_from_slice(&(part.len() as u64).to_be_bytes());
        bytes.extend_from_slice(part);
    }
    bytes
}

impl ActionBody {
    fn binding(&self) -> Result<Vec<u8>, String> {
        let json = |value: &Scope| serde_json::to_vec(value).map_err(|error| error.to_string());
        Ok(match self {
            Self::Endorse {
                subject,
                scope,
                reason,
                evidence,
            } => bind(&[
                subject.0.as_bytes(),
                &json(scope)?,
                reason.0.as_bytes(),
                &serde_json::to_vec(evidence).map_err(|error| error.to_string())?,
            ]),
            Self::RevokeEndorsement { subject, reason } => {
                bind(&[subject.0.as_bytes(), reason.0.as_bytes()])
            }
            Self::AdmitRoot {
                contribution_id,
                scope,
                reason,
            } => bind(&[
                contribution_id.0.as_bytes(),
                &json(scope)?,
                reason.0.as_bytes(),
            ]),
            Self::AdmitRootBound {
                contribution_id,
                scope,
                reason,
                binding_digest,
            } => bind(&[
                contribution_id.0.as_bytes(),
                &json(scope)?,
                reason.0.as_bytes(),
                binding_digest.as_deref().unwrap_or_default().as_bytes(),
            ]),
            Self::RevokeRoot {
                root_admission_id,
                reason,
            } => bind(&[root_admission_id.0.as_bytes(), reason.0.as_bytes()]),
            Self::Grant {
                subject,
                grant,
                scope,
                reason,
            } => {
                let scope = scope.as_ref().map(json).transpose()?.unwrap_or_default();
                bind(&[
                    subject.0.as_bytes(),
                    grant_key(*grant).as_bytes(),
                    &scope,
                    reason.0.as_bytes(),
                ])
            }
            Self::RevokeGrant {
                subject,
                grant,
                reason,
            } => bind(&[
                subject.0.as_bytes(),
                grant_key(*grant).as_bytes(),
                reason.0.as_bytes(),
            ]),
        })
    }
}

#[derive(Clone)]
struct Preview {
    kind: ActionKind,
    body: ActionBody,
    line: String,
    target: String,
}

impl Preview {
    fn domain(&self) -> RequestDomain {
        if matches!(self.body, ActionBody::AdmitRootBound { .. }) {
            RequestDomain::AdmitRootBound
        } else {
            self.kind.domain()
        }
    }

    fn path(&self) -> &'static str {
        if matches!(self.body, ActionBody::AdmitRootBound { .. }) {
            "/api/seeder/admit-root-bound"
        } else {
            self.kind.path()
        }
    }
}

#[derive(Serialize)]
struct SignedBody<'a> {
    nonce: &'a str,
    session_signature: SessionSignature,
    #[serde(flatten)]
    body: &'a ActionBody,
}

#[component]
pub(super) fn TrustActions(seeder: bool, admin: bool) -> impl IntoView {
    let context = use_session();
    let kind = RwSignal::new(if seeder {
        ActionKind::Endorse
    } else {
        ActionKind::Grant
    });
    let target = RwSignal::new(String::new());
    let public_label = RwSignal::new(String::new());
    let reason = RwSignal::new(String::new());
    let evidence = RwSignal::new(String::new());
    let grant = RwSignal::new(Grant::Seeder);
    let body = RwSignal::new(String::new());
    let look = RwSignal::new(String::new());
    let unrestricted = RwSignal::new(false);
    let catalog = RwSignal::new(None::<looklab_publish::SiteIndex>);
    let catalog_error = RwSignal::new(None::<String>);
    let target_error = RwSignal::new(None::<String>);
    let scope_error = RwSignal::new(None::<String>);
    let evidence_error = RwSignal::new(None::<String>);
    let reason_error = RwSignal::new(None::<String>);
    let status = RwSignal::new(None::<String>);
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let dialog = RwSignal::new(false);
    let pending = RwSignal::new(None::<Preview>);
    let root_preparation = RwSignal::new(None::<RootContextPreparation>);
    let pending_list = RwSignal::new(None::<Result<Vec<RootContextPreparation>, String>>);
    let selected_proposal = RwSignal::new(None::<RootContextPreparation>);
    let refresh_pending = move || {
        if seeder {
            spawn_local(async move {
                pending_list.set(Some(pending_roots().await));
            });
        }
    };
    refresh_pending();
    spawn_local(async move {
        match data::index().await {
            Ok(index) => catalog.set(Some(index)),
            Err(message) => catalog_error.set(Some(message)),
        }
    });
    let preview = move |_| {
        if busy.get_untracked() {
            return;
        }
        root_preparation.set(None);
        target_error.set(None);
        scope_error.set(None);
        evidence_error.set(None);
        reason_error.set(None);
        error.set(None);
        status.set(None);
        let action = kind.get_untracked();
        if !action.allowed(seeder, admin) {
            error.set(Some("Your profile cannot perform this action.".to_owned()));
            return;
        }
        let reason_text = reason.get_untracked().trim().to_owned();
        if reason_text.is_empty() {
            reason_error.set(Some("Explain the decision before reviewing it.".to_owned()));
            return;
        }
        let parsed_scope = if action == ActionKind::AdmitRoot
            && let Some(proposal) = selected_proposal.get_untracked()
        {
            Some(proposal.scope)
        } else if action.scoped() && !(action == ActionKind::Grant && unrestricted.get_untracked())
        {
            let parsed = (|| {
                let camera = body.get_untracked();
                let look = look.get_untracked();
                let camera = if camera.is_empty() {
                    None
                } else {
                    Some(BodyId::try_from(camera).map_err(|_| "Choose a valid camera.")?)
                };
                let look = if look.is_empty() {
                    None
                } else {
                    Some(LookSlug::try_from(look).map_err(|_| "Choose a valid look.")?)
                };
                Ok::<_, &str>(Scope::new([ScopeRule::new(camera, look)]))
            })();
            match parsed {
                Ok(scope) => Some(scope),
                Err(message) => {
                    scope_error.set(Some(message.to_owned()));
                    return;
                }
            }
        } else {
            None
        };
        let target_text = target.get_untracked();
        let reason = Reason(reason_text.clone());
        let evidence_list = if action == ActionKind::Endorse {
            match evidence_refs(&evidence.get_untracked()) {
                Ok(refs) => refs,
                Err(message) => {
                    evidence_error.set(Some(message));
                    return;
                }
            }
        } else {
            Vec::new()
        };
        let built = (|| {
            Ok::<_, String>(match action {
                ActionKind::Endorse => ActionBody::Endorse {
                    subject: SubjectId::parse(&target_text)?,
                    scope: parsed_scope.clone().ok_or("Choose a scope.")?,
                    reason,
                    evidence: evidence_list,
                },
                ActionKind::RevokeEndorsement => ActionBody::RevokeEndorsement {
                    subject: SubjectId::parse(&target_text)?,
                    reason,
                },
                ActionKind::AdmitRoot => ActionBody::AdmitRoot {
                    contribution_id: ContributionId::parse(&target_text)?,
                    scope: parsed_scope.clone().ok_or("Choose a scope.")?,
                    reason,
                },
                ActionKind::RevokeRoot => ActionBody::RevokeRoot {
                    root_admission_id: RootAdmissionId::parse(&target_text)?,
                    reason,
                },
                ActionKind::Grant => ActionBody::Grant {
                    subject: SubjectId::parse(&target_text)?,
                    grant: grant.get_untracked(),
                    scope: parsed_scope.clone(),
                    reason,
                },
                ActionKind::RevokeGrant => ActionBody::RevokeGrant {
                    subject: SubjectId::parse(&target_text)?,
                    grant: grant.get_untracked(),
                    reason,
                },
            })
        })();
        let body = match built {
            Ok(body) => body,
            Err(message) => {
                target_error.set(Some(message));
                return;
            }
        };
        let label = public_label.get_untracked();
        let label = if label.trim().is_empty() {
            "the selected record"
        } else {
            label.trim()
        };
        let scope_label = parsed_scope.as_ref().map(|scope| {
            scope
                .rules
                .iter()
                .map(ScopeRule::render)
                .collect::<Vec<_>>()
                .join("; ")
        });
        let verb = match action {
            ActionKind::Endorse => "Endorsed".to_owned(),
            ActionKind::RevokeEndorsement => "Revoked endorsement for".to_owned(),
            ActionKind::AdmitRoot => "Admitted reference data from".to_owned(),
            ActionKind::RevokeRoot => "Revoked reference admission for".to_owned(),
            ActionKind::Grant => format!("Granted {} to", grant_key(grant.get_untracked())),
            ActionKind::RevokeGrant => format!("Revoked {} from", grant_key(grant.get_untracked())),
        };
        let scope_line = scope_label
            .map(|scope| format!(" Scope: {scope}."))
            .unwrap_or_else(|| {
                if action == ActionKind::Grant {
                    " Scope: unrestricted.".to_owned()
                } else {
                    String::new()
                }
            });
        let mut entry = Preview {
            kind: action,
            body,
            line: format!("{verb} {label}.{scope_line} Reason: {reason_text}"),
            target: target_text.trim().to_ascii_lowercase(),
        };
        if let ActionBody::AdmitRoot {
            contribution_id,
            scope,
            reason,
        } = &entry.body
        {
            let contribution_id = contribution_id.clone();
            let scope = scope.clone();
            let reason = reason.clone();
            let label = label.to_owned();
            busy.set(true);
            spawn_local(async move {
                let result = prepare_root_context(&contribution_id, &scope).await;
                busy.set(false);
                let prepared = match result {
                    Ok(prepared) => prepared,
                    Err(message) => {
                        error.set(Some(message));
                        return;
                    }
                };
                root_preparation.set(Some(prepared.clone()));
                match prepared.status {
                    RootPreparationStatus::Legacy => {}
                    RootPreparationStatus::Ready => {
                        let Some(digest) = prepared.digest.filter(|digest| !digest.is_empty())
                        else {
                            error.set(Some(
                                "Ready context did not contain a binding digest.".to_owned(),
                            ));
                            return;
                        };
                        entry.body = ActionBody::AdmitRootBound {
                            contribution_id,
                            scope,
                            reason,
                            binding_digest: Some(digest),
                        };
                    }
                    RootPreparationStatus::AwaitingContext => {
                        if prepared.pending {
                            status.set(Some(
                                "Proposal already recorded; check again when context is available."
                                    .to_owned(),
                            ));
                            return;
                        }
                        entry.line = format!(
                            "Proposed reference data from {label}, awaiting context (not admitted).{scope_line} Reason: {reason_text}"
                        );
                        entry.body = ActionBody::AdmitRootBound {
                            contribution_id,
                            scope,
                            reason,
                            binding_digest: None,
                        };
                    }
                }
                pending.set(Some(entry));
                dialog.set(true);
            });
        } else {
            pending.set(Some(entry));
            dialog.set(true);
        }
    };
    let submit = move |_| {
        if busy.get_untracked() {
            return;
        }
        let Some(preview) = pending.get_untracked() else {
            return;
        };
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            dialog.set(false);
            let result = async {
                let crate::session::SessionState::SignedIn(session) = context.state.get_untracked() else {
                    return Err("Sign in to your profile before submitting this action.".to_owned());
                };
                let is_seeder = session.tier == webauthn::SessionTier::Seeder;
                let is_admin = session.roles.contains(&webauthn::SessionRole::Admin);
                if !preview.kind.allowed(is_seeder && seeder, is_admin && admin) {
                    return Err("Your current profile does not have permission for this action.".to_owned());
                }
                let binding = preview.body.binding()?;
                let signed = webauthn::authorized_json(preview.domain(), &binding).await?;
                let body = SignedBody {
                    nonce: &signed.nonce,
                    session_signature: signed.session_signature,
                    body: &preview.body,
                };
                let response = signed
                    .post(&api_url(preview.path()), &body)
                    .await?
                    .send()
                    .await
                    .map_err(|error| error.to_string())?;
                if !response.ok() { return Err(format!("The action was not recorded (HTTP {}). Check your role, scope and target, then review and confirm again.", response.status())); }
                if matches!(preview.body, ActionBody::AdmitRootBound { .. }) {
                    let recorded = response.json::<RecordedRootAction>().await
                        .map_err(|_| "The server did not return an admission status. Check pending proposals before trying again.".to_owned())?;
                    Ok(Some(recorded.status))
                } else {
                    response.json::<RecordedAction>().await
                        .map_err(|_| "The server did not return a recorded action. Review the public log before trying again.".to_owned())?;
                    Ok(None)
                }
            }.await;
            busy.set(false);
            match result {
                Ok(recorded) => {
                    status.set(Some(match recorded {
                        Some(RootAdmissionStatus::AwaitingContext) => {
                            "Pending proposal recorded; not admitted and has no reference weight."
                                .to_owned()
                        }
                        Some(RootAdmissionStatus::Admitted) => {
                            "Bound reference data admitted.".to_owned()
                        }
                        None => "Action recorded in the public audit log.".to_owned(),
                    }));
                    root_preparation.set(None);
                    selected_proposal.set(None);
                    refresh_pending();
                    pending.set(None);
                    reason.set(String::new());
                }
                Err(message) => error.set(Some(message)),
            }
        });
    };
    view! {
        <section class="trust-actions" hidden=!(seeder || admin)>
            <h3>"Trust actions"</h3>
            <p>"Every action is public and requires a reason."</p>
            <div hidden=!seeder>
                <h4>"Pending reference proposals"</h4>
                <button type="button" disabled=move || busy.get() on:click=move |_| refresh_pending()>"Refresh proposals"</button>
                {move || match pending_list.get() {
                    None => view! { <p>"Loading proposals…"</p> }.into_any(),
                    Some(Err(message)) => view! { <p role="alert" class="error">{message}</p> }.into_any(),
                    Some(Ok(proposals)) if proposals.is_empty() => view! { <p>"No pending proposals."</p> }.into_any(),
                    Some(Ok(proposals)) => view! {
                        <ul>{proposals.into_iter().map(|proposal| {
                            let description = format!("{} — {} — {}", proposal.contribution_id,
                                proposal.scope.rules.iter().map(ScopeRule::render).collect::<Vec<_>>().join("; "),
                                if proposal.status == RootPreparationStatus::Ready { "Context ready" } else { "Awaiting context" });
                            view! { <li>{description} " "
                                <button type="button" disabled=move || busy.get() on:click=move |_| {
                                    target.set(proposal.contribution_id.clone());
                                    kind.set(ActionKind::AdmitRoot);
                                    selected_proposal.set(Some(proposal.clone()));
                                    root_preparation.set(None);
                                }>"Review binding"</button>
                            </li> }
                        }).collect_view()}</ul>
                    }.into_any(),
                }}
            </div>
            <form on:submit=move |event| {
                event.prevent_default();
                preview(event);
            }>
                <fieldset disabled=move || busy.get()>
                    <div class="review-form-grid">
                        <label>
                            "Action"
                            <select prop:value=move || kind.get().key() on:change=move |event| {
                                if let Some(action) = ActionKind::parse(&event_target_value(&event))
                                    .filter(|action| action.allowed(seeder, admin))
                                {
                                    kind.set(action);
                                    selected_proposal.set(None);
                                    root_preparation.set(None);
                                }
                            }>
                                {[ActionKind::Endorse, ActionKind::RevokeEndorsement,
                                    ActionKind::AdmitRoot, ActionKind::RevokeRoot,
                                    ActionKind::Grant, ActionKind::RevokeGrant]
                                    .into_iter()
                                    .filter(|action| action.allowed(seeder, admin))
                                    .map(|action| view! {
                                        <option value=action.key()>{action.label()}</option>
                                    }).collect_view()}
                            </select>
                        </label>
                        <label>
                            "Public display name or record label (optional)"
                            <input
                                prop:value=move || public_label.get()
                                on:input=move |event| public_label.set(event_target_value(&event))
                            />
                        </label>
                    </div>
                    <ui::Disclosure summary="Technical details".to_owned() open=true>
                        <label>
                            {move || match kind.get() {
                                ActionKind::AdmitRoot => "Contribution ID",
                                ActionKind::RevokeRoot => "Reference admission ID",
                                _ => "Contributor internal ID",
                            }}
                            <input
                                required=true
                                aria-invalid=move || target_error.get().is_some().to_string()
                                prop:value=move || target.get()
                                on:input=move |event| {
                                    target.set(event_target_value(&event));
                                    selected_proposal.set(None);
                                    root_preparation.set(None);
                                }
                            />
                        </label>
                        {move || target_error.get().map(|message| view! {
                            <p class="error" role="alert">{message}</p>
                        })}
                        <p class="muted">
                            "Use the internal ID from the review queue or public list, not a passkey credential or public key."
                        </p>
                    </ui::Disclosure>
                    <div hidden=move || !matches!(kind.get(), ActionKind::Grant | ActionKind::RevokeGrant)>
                        <label>
                            "Role or tier"
                            <select on:change=move |event| {
                                match event_target_value(&event).as_str() {
                                    "seeder" => grant.set(Grant::Seeder),
                                    "moderator" => grant.set(Grant::Moderator),
                                    "admin" => grant.set(Grant::Admin),
                                    _ => {}
                                }
                            }>
                                <option value="seeder">"Seeder"</option>
                                <option value="moderator">"Moderator"</option>
                                <option value="admin">"Administrator"</option>
                            </select>
                        </label>
                    </div>
                    <div hidden=move || !kind.get().scoped()>
                        {move || selected_proposal.get().map(|proposal| view! {
                            <p>"Exact pending scope: "
                                {proposal.scope.rules.iter().map(ScopeRule::render).collect::<Vec<_>>().join("; ")}
                                <button type="button" on:click=move |_| { selected_proposal.set(None); root_preparation.set(None); }>"Change scope"</button>
                            </p>
                        })}
                        <h4>"Applies to"</h4>
                        <label hidden=move || kind.get() != ActionKind::Grant>
                            <input
                                type="checkbox"
                                prop:checked=move || unrestricted.get()
                                on:change=move |event| unrestricted.set(event_target_checked(&event))
                            />
                            "Unrestricted grant"
                        </label>
                        <div hidden=move || selected_proposal.get().is_some() || kind.get() == ActionKind::Grant && unrestricted.get()>
                            <div class="review-form-grid">
                                <label>
                                    "Camera"
                                    <select
                                        prop:value=move || body.get()
                                        on:change=move |event| { body.set(event_target_value(&event)); root_preparation.set(None); }
                                    >
                                        <option value="">"Any camera"</option>
                                        {move || catalog.get().map(|index| index.bodies.into_iter()
                                            .map(|camera| view! {
                                                <option value=camera.id.to_string()>
                                                    {format!("{} {}", camera.make, camera.model)}
                                                </option>
                                            }).collect_view())}
                                    </select>
                                </label>
                                <label>
                                    "Look"
                                    <select
                                        prop:value=move || look.get()
                                        on:change=move |event| { look.set(event_target_value(&event)); root_preparation.set(None); }
                                    >
                                        <option value="">"Any look"</option>
                                        {move || catalog.get().map(|index| index.looks.into_iter()
                                            .map(|look| view! {
                                                <option value=look.slug.to_string()>{look.name}</option>
                                            }).collect_view())}
                                    </select>
                                </label>
                            </div>
                            <p class="muted">
                                "Both choices must match. Any camera and any look covers all contributions."
                            </p>
                            {move || catalog_error.get().map(|message| view! {
                                <p class="error" role="alert">
                                    {format!("Camera and look choices could not load: {message}")}
                                </p>
                            })}
                        </div>
                        {move || scope_error.get().map(|message| view! {
                            <p class="error" role="alert">{message}</p>
                        })}
                    </div>
                    <div hidden=move || kind.get() != ActionKind::Endorse>
                        <label for="endorse-evidence">
                            "Evidence references (one per line, optional)"
                        </label>
                        <textarea
                            id="endorse-evidence"
                            rows="2"
                            prop:value=move || evidence.get()
                            on:input=move |event| evidence.set(event_target_value(&event))
                        ></textarea>
                        <p class="muted">
                            "Use contribution:<uuid>, image:<uuid>, or a bare contribution or image id. Chart-session labels are also kept as human evidence. Deferred monochrome contributions and their images cannot be endorsed."
                        </p>
                        {move || evidence_error.get().map(|message| view! {
                            <p class="error" role="alert">{message}</p>
                        })}
                    </div>
                    <label>
                        "Public reason (required)"
                        <textarea
                            required=true
                            rows="3"
                            aria-invalid=move || reason_error.get().is_some().to_string()
                            prop:value=move || reason.get()
                            on:input=move |event| reason.set(event_target_value(&event))
                        ></textarea>
                    </label>
                    {move || reason_error.get().map(|message| view! {
                        <p class="error" role="alert">{message}</p>
                    })}
                    {move || root_preparation.get().map(|prepared| view! {
                        <p role="status">{match prepared.status {
                            RootPreparationStatus::Legacy => "Legacy reference method; no bound context required.".to_owned(),
                            RootPreparationStatus::Ready => format!("Context ready ({} cases). Binding digest: {}", prepared.case_count, prepared.digest.unwrap_or_default()),
                            RootPreparationStatus::AwaitingContext => match prepared.reason {
                                Some(reason) => format!("Awaiting context; not admitted. Reason: {}.", reason.replace('_', " ")),
                                None => "Awaiting context; not admitted.".to_owned(),
                            },
                        }}</p>
                    })}
                    <button type="submit">{move || if kind.get() == ActionKind::AdmitRoot { "Check context and review decision" } else { "Review public audit entry" }}</button>
                </fieldset>
            </form>
            <ui::Dialog title="Review trust action".to_owned() open=dialog>
                <h3>"Public audit-log preview"</h3>
                <p>
                    {move || pending.get().map(|preview| preview.line).unwrap_or_default()}
                </p>
                {move || root_preparation.get().map(|prepared| view! {
                    <p>{match prepared.status {
                        RootPreparationStatus::Ready => format!("Prepared {} cases. Exact binding digest: {}", prepared.case_count, prepared.digest.unwrap_or_default()),
                        RootPreparationStatus::AwaitingContext => "This proposal is pending only; it does not admit reference data.".to_owned(),
                        RootPreparationStatus::Legacy => "Legacy method; no context binding required.".to_owned(),
                    }}</p>
                })}
                <p>
                    "Your profile is recorded as the actor. Display labels here are for review; the public record identifies the exact target below."
                </p>
                <ui::Disclosure summary="Technical details".to_owned()>
                    <p>
                        {move || pending.get()
                            .map(|preview| format!("Target: {}", preview.target))
                            .unwrap_or_default()}
                    </p>
                    <pre>
                        {move || pending.get()
                            .and_then(|preview| serde_json::to_string_pretty(&preview.body).ok())
                            .unwrap_or_default()}
                    </pre>
                </ui::Disclosure>
                <button type="button" disabled=move || busy.get() on:click=submit>
                    {move || match pending.get().map(|preview| preview.body) {
                        Some(ActionBody::AdmitRootBound { binding_digest: None, .. }) => "Record pending proposal (no admission)",
                        Some(ActionBody::AdmitRootBound { binding_digest: Some(_), .. }) => "Approve exact binding and admit",
                        _ => "Submit action",
                    }}
                </button>
            </ui::Dialog>
            {move || busy.get().then(|| view! {
                <p role="status">"Checking or submitting the action…"</p>
            })}
            {move || error.get().map(|message| view! {
                <p class="error" role="alert">{message}</p>
            })}
            {move || status.get().map(|message| view! {
                <p class="valid" role="status">
                    {message}
                    <a href=crate::base::site_url("/community/log")>" View public audit log"</a>
                </p>
            })}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_evidence_is_normalized_and_deduplicated() {
        let refs = evidence_refs(
            "contribution:01234567-89ab-cdef-0123-456789abcdef\n\
             image:0123456789abcdef0123456789abcdef\n\
             0123456789abcdef0123456789abcdef\n\
             contribution:0123456789abcdef0123456789abcdef",
        )
        .expect("valid evidence");

        assert_eq!(
            refs.iter().map(EvidenceRef::as_str).collect::<Vec<_>>(),
            vec![
                "contribution:01234567-89ab-cdef-0123-456789abcdef",
                "image:01234567-89ab-cdef-0123-456789abcdef",
                "01234567-89ab-cdef-0123-456789abcdef",
            ]
        );
    }

    #[test]
    fn human_evidence_labels_pass_through() {
        let refs = evidence_refs("chart-session-1\n\n  field-note: white end clipped  ")
            .expect("human labels are allowed");
        assert_eq!(
            refs.iter().map(EvidenceRef::as_str).collect::<Vec<_>>(),
            vec!["chart-session-1", "field-note: white end clipped"]
        );
    }

    #[test]
    fn malformed_internal_evidence_is_rejected() {
        assert!(evidence_refs("contribution:not-a-uuid").is_err());
        assert!(evidence_refs("image:1234").is_err());
        assert!(evidence_refs("contribution:").is_err());
    }

    #[test]
    fn pending_and_admitted_responses_are_distinct() {
        let parse = |status: &str| {
            serde_json::from_value::<RecordedRootAction>(serde_json::json!({"status": status}))
                .unwrap()
                .status
        };
        assert_eq!(
            parse("awaiting_context"),
            RootAdmissionStatus::AwaitingContext
        );
        assert_eq!(parse("admitted"), RootAdmissionStatus::Admitted);
        assert!(serde_json::from_str::<RecordedRootAction>("{}").is_err());
        assert!(serde_json::from_str::<RecordedRootAction>(r#"{"status":"ready"}"#).is_err());
    }

    #[test]
    fn empty_evidence_sends_nothing() {
        assert!(evidence_refs(" \n\t ").expect("empty evidence").is_empty());
    }

    #[test]
    fn too_many_evidence_references_are_rejected() {
        let text = (0..=MAX_EVIDENCE_REFS)
            .map(|index| format!("chart-{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(evidence_refs(&text).is_err());
    }
}
