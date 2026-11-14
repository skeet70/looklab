// SPDX-License-Identifier: AGPL-3.0-or-later
//! Browser profile and sign-in requests.

use crate::{
    idb,
    webauthn::{Session, SessionRole, SessionTier, SignInError},
};
use leptos::prelude::*;
use wasm_bindgen::JsValue;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum SessionState {
    #[default]
    SignedOut,
    SignedIn(Session),
}

#[derive(Clone, Copy)]
pub struct SessionContext {
    pub state: RwSignal<SessionState>,
    pub dialog_open: RwSignal<bool>,
    /// False until the stored token has been checked, or an explicit sign-in or
    /// sign-out supersedes that check.
    pub ready: RwSignal<bool>,
    /// Why a stored sign-in could not be restored, when it is worth showing.
    pub notice: RwSignal<Option<String>>,
    generation: RwSignal<u64>,
    waiters: StoredValue<Vec<js_sys::Function>, LocalStorage>,
}

pub fn provide_session() -> SessionContext {
    let context = SessionContext {
        state: RwSignal::new(SessionState::SignedOut),
        dialog_open: RwSignal::new(false),
        ready: RwSignal::new(false),
        notice: RwSignal::new(None),
        generation: RwSignal::new(0),
        waiters: StoredValue::new_local(Vec::new()),
    };
    provide_context(context);
    Effect::new(move |_| {
        if !context.dialog_open.get() {
            let signed_in = matches!(context.state.get_untracked(), SessionState::SignedIn(_));
            context.waiters.update_value(|waiters| {
                for resolve in waiters.drain(..) {
                    let _ = resolve.call1(&JsValue::NULL, &JsValue::from_bool(signed_in));
                }
            });
        }
    });
    leptos::task::spawn_local(idb::remove_legacy_status_token());
    let generation = context.generation.get_untracked();
    leptos::task::spawn_local(async move {
        let stored_text = idb::get(idb::StorageKey::SESSION).await.ok().flatten();
        let stored = stored_text
            .as_deref()
            .and_then(|text| serde_json::from_str::<Session>(text).ok());
        if let Some(stored) = stored
            && !stored.expired()
        {
            match crate::webauthn::restore_session().await {
                Ok(session) if context.generation.get_untracked() == generation => {
                    let serialized = serde_json::to_string(&session).unwrap_or_default();
                    let expected = stored_text.as_deref().unwrap_or_default();
                    if idb::replace_if_matches(idb::StorageKey::SESSION, expected, &serialized)
                        .await
                        .unwrap_or(false)
                    {
                        context.state.set(SessionState::SignedIn(session));
                    }
                }
                Err(error @ SignInError::ClockSkew)
                    if context.generation.get_untracked() == generation =>
                {
                    context.notice.set(Some(error.to_string()));
                }
                _ => {}
            }
        }
        context.ready.set(true);
    });
    context
}

pub fn use_session() -> SessionContext {
    expect_context()
}

impl SessionContext {
    pub fn can_review(self) -> bool {
        matches!(self.state.get(), SessionState::SignedIn(session) if session.tier == SessionTier::Seeder || session.roles.iter().any(|role| matches!(role, SessionRole::Moderator | SessionRole::Admin)))
    }
    /// Adopts a session that sign-in already stored with its key.
    pub fn adopt_signed_in(self, session: Session) {
        self.supersede_restore();
        self.apply_signed_in(session);
    }

    fn supersede_restore(self) {
        self.generation.update(|generation| *generation += 1);
        self.ready.set(true);
    }

    fn apply_signed_in(self, session: Session) {
        self.state.set(SessionState::SignedIn(session));
        self.dialog_open.set(false);
    }

    pub async fn sign_out(self) -> Result<(), String> {
        self.end_session(false).await
    }

    pub async fn sign_out_everywhere(self) -> Result<(), String> {
        self.end_session(true).await
    }

    async fn end_session(self, everywhere: bool) -> Result<(), String> {
        self.supersede_restore();
        let (stored, pair) = idb::session_bundle().await?;
        let revoked = match (stored.as_deref(), pair.as_ref()) {
            (Some(stored), Some(pair)) => {
                if everywhere {
                    crate::webauthn::sign_out_everywhere(stored, pair).await
                } else {
                    crate::webauthn::revoke_session(stored, pair).await
                }
            }
            (None, _) if everywhere => Err(SignInError::MissingCredential),
            (None, _) => Ok(()),
            (Some(_), None) => Err(SignInError::Storage),
        };
        if everywhere && let Err(error) = &revoked {
            return Err(error.to_string());
        }
        idb::remove_session_if_matches(stored.as_deref()).await?;
        self.state.set(SessionState::SignedOut);
        match revoked {
            Ok(()) => Ok(()),
            Err(SignInError::ClockSkew) => Err(
                "This browser is signed out, but looklab could not end the session. Set the device clock to automatic, then sign in and use Sign out everywhere."
                    .to_owned(),
            ),
            Err(_) => Ok(()),
        }
    }

    pub async fn require_profile(self) -> Option<Session> {
        if let SessionState::SignedIn(session) = self.state.get_untracked() {
            return Some(session);
        }
        let promise = js_sys::Promise::new(&mut |resolve, _| {
            self.waiters.update_value(|waiters| waiters.push(resolve));
        });
        self.dialog_open.set(true);
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
        match self.state.get_untracked() {
            SessionState::SignedIn(session) => Some(session),
            SessionState::SignedOut => None,
        }
    }
}
