// SPDX-License-Identifier: AGPL-3.0-or-later
//! Browser profile and sign-in requests.

use crate::{
    idb,
    webauthn::{Session, SessionRole, SessionTier},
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
    generation: RwSignal<u64>,
    waiters: StoredValue<Vec<js_sys::Function>, LocalStorage>,
}

pub fn provide_session() -> SessionContext {
    let context = SessionContext {
        state: RwSignal::new(SessionState::SignedOut),
        dialog_open: RwSignal::new(false),
        ready: RwSignal::new(false),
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
        let stored = idb::get(idb::StorageKey::SESSION)
            .await
            .ok()
            .flatten()
            .and_then(|text| serde_json::from_str::<Session>(&text).ok());
        if let Some(stored) = stored
            && !stored.expired()
            && let Ok(session) = crate::webauthn::restore_session().await
            && context.generation.get_untracked() == generation
        {
            let _ = idb::put(
                idb::StorageKey::SESSION,
                &serde_json::to_string(&session).unwrap_or_default(),
            )
            .await;
            context.state.set(SessionState::SignedIn(session));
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
    pub async fn set_signed_in(self, session: Session) -> Result<(), String> {
        self.supersede_restore();
        idb::put(
            idb::StorageKey::SESSION,
            &serde_json::to_string(&session).map_err(|error| error.to_string())?,
        )
        .await?;
        self.apply_signed_in(session);
        Ok(())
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
        self.supersede_restore();
        let _ = crate::webauthn::revoke_session().await;
        idb::remove(idb::StorageKey::SESSION).await?;
        idb::remove(idb::StorageKey::CREDENTIAL).await?;
        crate::session_key::clear().await;
        self.state.set(SessionState::SignedOut);
        Ok(())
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
