// SPDX-License-Identifier: AGPL-3.0-or-later
//! Best-effort IndexedDB drafts, the session token and the session key
//! ([docs/08 §4](../../../docs/08-ui.md)).

use js_sys::Promise;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    Event, IdbDatabase, IdbOpenDbRequest, IdbRequest, IdbTransaction, IdbTransactionMode,
    IdbVersionChangeEvent,
};

const DATABASE: &str = "looklab";
const DATABASE_VERSION: u32 = 3;
const STORE: &str = "kv";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageKey(&'static str);

impl StorageKey {
    pub const CREDENTIAL: Self = Self("credential-id");
    pub const SESSION: Self = Self("session");
    pub const PENDING_PROFILE: Self = Self("pending-profile");
    pub const DRAFT: Self = Self("contribution-draft");
}

pub const SESSION_KEY_NAME: &str = "session-key";

/// # Errors
/// Reports an unavailable or failing IndexedDB.
pub async fn put(key: StorageKey, value: &str) -> Result<(), String> {
    let db = open().await?;
    let transaction = db
        .transaction_with_str_and_mode(STORE, IdbTransactionMode::Readwrite)
        .map_err(|error| format!("{error:?}"))?;
    let store = transaction
        .object_store(STORE)
        .map_err(|error| format!("{error:?}"))?;
    let request = store
        .put_with_key(&JsValue::from_str(value), &JsValue::from_str(key.0))
        .map_err(|error| format!("{error:?}"))?;
    JsFuture::from(request_success(&request))
        .await
        .map(|_| ())
        .map_err(|error| format!("{error:?}"))
}

pub async fn put_and_remove_atomically(
    key: StorageKey,
    value: &str,
    removed: StorageKey,
) -> Result<(), String> {
    let db = open().await?;
    let transaction = db
        .transaction_with_str_and_mode(STORE, IdbTransactionMode::Readwrite)
        .map_err(|error| format!("{error:?}"))?;
    let store = transaction
        .object_store(STORE)
        .map_err(|error| format!("{error:?}"))?;
    let operations = (|| {
        store.put_with_key(&JsValue::from_str(value), &JsValue::from_str(key.0))?;
        store.delete(&JsValue::from_str(removed.0))?;
        Ok::<(), JsValue>(())
    })();
    if let Err(error) = operations {
        let _ = transaction.abort();
        return Err(format!("{error:?}"));
    }
    let completed = Promise::new(&mut |resolve, reject| {
        let complete = Closure::once_into_js(move |_event: Event| {
            let _ = resolve.call0(&JsValue::NULL);
        });
        transaction.set_oncomplete(Some(complete.unchecked_ref()));
        let abort = Closure::once_into_js(move |_event: Event| {
            let _ = reject.call1(
                &JsValue::NULL,
                &JsValue::from_str("IndexedDB transaction failed"),
            );
        });
        transaction.set_onabort(Some(abort.unchecked_ref()));
    });
    JsFuture::from(completed)
        .await
        .map(|_| ())
        .map_err(|error| format!("{error:?}"))
}

/// Stores the token, its certified key and the credential id in one
/// transaction, so a cancelled or failed write leaves no mismatched pair.
///
/// # Errors
/// Reports an unavailable or failing IndexedDB.
pub async fn store_session(
    session: &str,
    key: &JsValue,
    credential: &str,
    pending: Option<StorageKey>,
) -> Result<(), String> {
    let db = open().await?;
    let transaction = db
        .transaction_with_str_and_mode(STORE, IdbTransactionMode::Readwrite)
        .map_err(|error| format!("{error:?}"))?;
    let store = transaction
        .object_store(STORE)
        .map_err(|error| format!("{error:?}"))?;
    let operations = (|| {
        store.put_with_key(
            &JsValue::from_str(session),
            &JsValue::from_str(StorageKey::SESSION.0),
        )?;
        store.put_with_key(key, &JsValue::from_str(SESSION_KEY_NAME))?;
        store.put_with_key(
            &JsValue::from_str(credential),
            &JsValue::from_str(StorageKey::CREDENTIAL.0),
        )?;
        if let Some(pending) = pending {
            store.delete(&JsValue::from_str(pending.0))?;
        }
        Ok::<(), JsValue>(())
    })();
    if let Err(error) = operations {
        let _ = transaction.abort();
        return Err(format!("{error:?}"));
    }
    let completed = transaction_complete(&transaction);
    JsFuture::from(completed)
        .await
        .map(|_| ())
        .map_err(|error| format!("{error:?}"))
}

/// Replaces `key` only when its stored string still equals `expected`, in one
/// transaction, so a stale restore cannot overwrite a newer sign-in.
///
/// # Errors
/// Reports an unavailable or failing IndexedDB.
pub async fn replace_if_matches(
    key: StorageKey,
    expected: &str,
    value: &str,
) -> Result<bool, String> {
    let db = open().await?;
    let transaction = db
        .transaction_with_str_and_mode(STORE, IdbTransactionMode::Readwrite)
        .map_err(|error| format!("{error:?}"))?;
    let store = transaction
        .object_store(STORE)
        .map_err(|error| format!("{error:?}"))?;
    let request = store
        .get(&JsValue::from_str(key.0))
        .map_err(|error| format!("{error:?}"))?;
    let replaced = std::rc::Rc::new(std::cell::Cell::new(false));
    let matched = std::rc::Rc::clone(&replaced);
    let expected = expected.to_owned();
    let value = value.to_owned();
    let key_name = key.0;
    let store_for_get = store.clone();
    let transaction_for_get = transaction.clone();
    let on_get = Closure::once_into_js(move |event: Event| {
        let Some(target) = event.target() else {
            return;
        };
        let Ok(request) = target.dyn_into::<IdbRequest>() else {
            return;
        };
        let current = request.result().ok().and_then(|result| result.as_string());
        if current.as_deref() != Some(expected.as_str()) {
            return;
        }
        if store_for_get
            .put_with_key(&JsValue::from_str(&value), &JsValue::from_str(key_name))
            .is_err()
        {
            let _ = transaction_for_get.abort();
            return;
        }
        matched.set(true);
    });
    request.set_onsuccess(Some(on_get.unchecked_ref()));
    let completed = Promise::new(&mut |resolve, reject| {
        let replaced = std::rc::Rc::clone(&replaced);
        let complete = Closure::once_into_js(move |_event: Event| {
            let _ = resolve.call1(&JsValue::NULL, &JsValue::from_bool(replaced.get()));
        });
        transaction.set_oncomplete(Some(complete.unchecked_ref()));
        let abort = Closure::once_into_js(move |_event: Event| {
            let _ = reject.call1(
                &JsValue::NULL,
                &JsValue::from_str("IndexedDB transaction failed"),
            );
        });
        transaction.set_onabort(Some(abort.unchecked_ref()));
    });
    JsFuture::from(completed)
        .await
        .map_err(|error| format!("{error:?}"))?
        .as_bool()
        .ok_or_else(|| "IndexedDB returned no replacement result".to_owned())
}

/// Waits for an IndexedDB transaction to commit.
fn transaction_complete(transaction: &IdbTransaction) -> Promise {
    let transaction = transaction.clone();
    Promise::new(&mut move |resolve, reject| {
        let complete = Closure::once_into_js(move |_event: Event| {
            let _ = resolve.call0(&JsValue::NULL);
        });
        transaction.set_oncomplete(Some(complete.unchecked_ref()));
        let abort = Closure::once_into_js(move |_event: Event| {
            let _ = reject.call1(
                &JsValue::NULL,
                &JsValue::from_str("IndexedDB transaction failed"),
            );
        });
        transaction.set_onabort(Some(abort.unchecked_ref()));
    })
}

/// # Errors
/// Reports an unavailable or failing IndexedDB.
pub async fn get(key: StorageKey) -> Result<Option<String>, String> {
    let db = open().await?;
    let transaction = db
        .transaction_with_str_and_mode(STORE, IdbTransactionMode::Readonly)
        .map_err(|error| format!("{error:?}"))?;
    let store = transaction
        .object_store(STORE)
        .map_err(|error| format!("{error:?}"))?;
    let request = store
        .get(&JsValue::from_str(key.0))
        .map_err(|error| format!("{error:?}"))?;
    let value = JsFuture::from(request_success(&request))
        .await
        .map_err(|error| format!("{error:?}"))?;
    Ok(value.as_string())
}

pub async fn remove(key: StorageKey) -> Result<(), String> {
    let db = open().await?;
    let transaction = db
        .transaction_with_str_and_mode(STORE, IdbTransactionMode::Readwrite)
        .map_err(|error| format!("{error:?}"))?;
    let store = transaction
        .object_store(STORE)
        .map_err(|error| format!("{error:?}"))?;
    let request = store
        .delete(&JsValue::from_str(key.0))
        .map_err(|error| format!("{error:?}"))?;
    JsFuture::from(request_success(&request))
        .await
        .map(|_| ())
        .map_err(|error| format!("{error:?}"))
}

/// Deletes the pre-cutover `status-token` value, which nothing reads now.
pub async fn remove_legacy_status_token() {
    let Ok(db) = open().await else {
        return;
    };
    let Ok(transaction) = db.transaction_with_str_and_mode(STORE, IdbTransactionMode::Readwrite)
    else {
        return;
    };
    let Ok(store) = transaction.object_store(STORE) else {
        return;
    };
    if let Ok(request) = store.delete(&JsValue::from_str("status-token")) {
        let _ = JsFuture::from(request_success(&request)).await;
    }
}

/// # Errors
/// Reports an unavailable or failing IndexedDB.
pub async fn session_key() -> Result<Option<JsValue>, String> {
    let db = open().await?;
    let transaction = db
        .transaction_with_str_and_mode(STORE, IdbTransactionMode::Readonly)
        .map_err(|error| format!("{error:?}"))?;
    let store = transaction
        .object_store(STORE)
        .map_err(|error| format!("{error:?}"))?;
    let request = store
        .get(&JsValue::from_str(SESSION_KEY_NAME))
        .map_err(|error| format!("{error:?}"))?;
    let value = JsFuture::from(request_success(&request))
        .await
        .map_err(|error| format!("{error:?}"))?;
    Ok((!value.is_undefined() && !value.is_null()).then_some(value))
}

/// Reads the session text and its key from one consistent storage snapshot.
///
/// # Errors
/// Reports an unavailable or failing IndexedDB.
pub async fn session_bundle() -> Result<(Option<String>, Option<JsValue>), String> {
    let db = open().await?;
    let transaction = db
        .transaction_with_str_and_mode(STORE, IdbTransactionMode::Readonly)
        .map_err(|error| format!("{error:?}"))?;
    let store = transaction
        .object_store(STORE)
        .map_err(|error| format!("{error:?}"))?;
    let session = store
        .get(&JsValue::from_str(StorageKey::SESSION.0))
        .map_err(|error| format!("{error:?}"))?;
    let key = store
        .get(&JsValue::from_str(SESSION_KEY_NAME))
        .map_err(|error| format!("{error:?}"))?;
    let session = request_success(&session);
    let key = request_success(&key);
    let session = JsFuture::from(session)
        .await
        .map_err(|error| format!("{error:?}"))?;
    let key = JsFuture::from(key)
        .await
        .map_err(|error| format!("{error:?}"))?;
    Ok((
        session.as_string(),
        (!key.is_undefined() && !key.is_null()).then_some(key),
    ))
}

/// Removes the complete session bundle only if no newer sign-in replaced it.
///
/// # Errors
/// Reports an unavailable or failing IndexedDB.
pub async fn remove_session_if_matches(expected: Option<&str>) -> Result<(), String> {
    let db = open().await?;
    let transaction = db
        .transaction_with_str_and_mode(STORE, IdbTransactionMode::Readwrite)
        .map_err(|error| format!("{error:?}"))?;
    let store = transaction
        .object_store(STORE)
        .map_err(|error| format!("{error:?}"))?;
    let request = store
        .get(&JsValue::from_str(StorageKey::SESSION.0))
        .map_err(|error| format!("{error:?}"))?;
    let expected = expected.map(str::to_owned);
    let store_for_get = store.clone();
    let transaction_for_get = transaction.clone();
    let on_get = Closure::once_into_js(move |event: Event| {
        let Some(target) = event.target() else {
            return;
        };
        let Ok(request) = target.dyn_into::<IdbRequest>() else {
            return;
        };
        let current = request.result().ok().and_then(|value| value.as_string());
        if current != expected {
            return;
        }
        for key in [
            StorageKey::SESSION.0,
            StorageKey::CREDENTIAL.0,
            SESSION_KEY_NAME,
        ] {
            if store_for_get.delete(&JsValue::from_str(key)).is_err() {
                let _ = transaction_for_get.abort();
                return;
            }
        }
    });
    request.set_onsuccess(Some(on_get.unchecked_ref()));
    JsFuture::from(transaction_complete(&transaction))
        .await
        .map(|_| ())
        .map_err(|error| format!("{error:?}"))
}

async fn open() -> Result<IdbDatabase, String> {
    let window = web_sys::window().ok_or_else(|| "no window".to_owned())?;
    let factory = window
        .indexed_db()
        .map_err(|error| format!("{error:?}"))?
        .ok_or_else(|| "IndexedDB is unavailable".to_owned())?;
    let request: IdbOpenDbRequest = factory
        .open_with_u32(DATABASE, DATABASE_VERSION)
        .map_err(|error| format!("{error:?}"))?;
    let upgrade = Closure::once_into_js(move |event: IdbVersionChangeEvent| {
        let Some(target) = event.target() else {
            return;
        };
        let Ok(request) = target.dyn_into::<IdbOpenDbRequest>() else {
            return;
        };
        let Ok(database) = request.result() else {
            return;
        };
        let Ok(database) = database.dyn_into::<IdbDatabase>() else {
            return;
        };
        if !database.object_store_names().contains(STORE) {
            let _ = database.create_object_store(STORE);
        }
        if database.object_store_names().contains("keys") {
            let _ = database.delete_object_store("keys");
        }
    });
    request.set_onupgradeneeded(Some(upgrade.unchecked_ref()));
    let opened = Promise::new(&mut |resolve, reject| {
        let success_request = request.clone();
        let onsuccess = Closure::once_into_js(move |_event: Event| {
            let _ = resolve.call1(
                &JsValue::NULL,
                &success_request.result().unwrap_or(JsValue::UNDEFINED),
            );
        });
        request.set_onsuccess(Some(onsuccess.unchecked_ref()));
        let blocked_reject = reject.clone();
        let blocked = Closure::once_into_js(move |_event: Event| {
            let _ = blocked_reject.call1(
                &JsValue::NULL,
                &JsValue::from_str("IndexedDB is blocked by another tab"),
            );
        });
        request.set_onblocked(Some(blocked.unchecked_ref()));
        let error = Closure::once_into_js(move |_event: Event| {
            let _ = reject.call1(
                &JsValue::NULL,
                &JsValue::from_str("IndexedDB failed to open"),
            );
        });
        request.set_onerror(Some(error.unchecked_ref()));
    });
    JsFuture::from(opened)
        .await
        .map_err(|error| format!("{error:?}"))?
        .dyn_into::<IdbDatabase>()
        .map_err(|_| "IndexedDB did not return a database".to_owned())
}

fn request_success(request: &IdbRequest) -> Promise {
    let request = request.clone();
    Promise::new(&mut move |resolve, reject| {
        let result_request = request.clone();
        let onsuccess = Closure::once_into_js(move |_event: Event| {
            let value = result_request.result().unwrap_or(JsValue::UNDEFINED);
            let _ = resolve.call1(&JsValue::NULL, &value);
        });
        request.set_onsuccess(Some(onsuccess.unchecked_ref()));
        let onerror = Closure::once_into_js(move |_event: Event| {
            let _ = reject.call1(
                &JsValue::NULL,
                &JsValue::from_str("IndexedDB request failed"),
            );
        });
        request.set_onerror(Some(onerror.unchecked_ref()));
    })
}
