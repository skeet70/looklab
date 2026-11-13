// SPDX-License-Identifier: AGPL-3.0-or-later
//! The browser's session key: one non-extractable ECDSA P-256 key, created at
//! sign-in and used to sign every action ([docs/05 §2](../../../docs/05-trust-and-integrity.md)).
//!
//! The private key never leaves WebCrypto; only the 65-byte public point is
//! exported, and only at sign-in, where the passkey assertion certifies it.

use std::cell::Cell;

use js_sys::{Array, Object, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{CryptoKey, SubtleCrypto};

use looklab_upload::{SessionPublicKey, SessionSignature};

use crate::idb;

const ALGORITHM: &str = "ECDSA";
const CURVE: &str = "P-256";
const HASH: &str = "SHA-256";

thread_local! {
    static LOGGED: Cell<bool> = const { Cell::new(false) };
}

fn subtle() -> Result<SubtleCrypto, String> {
    let window = web_sys::window().ok_or_else(|| "no window".to_owned())?;
    let crypto = window.crypto().map_err(|error| format!("{error:?}"))?;
    Ok(crypto.subtle())
}

fn field(pair: &JsValue, name: &str) -> Result<CryptoKey, String> {
    Reflect::get(pair, &JsValue::from_str(name))
        .map_err(|error| format!("{error:?}"))?
        .dyn_into::<CryptoKey>()
        .map_err(|_| format!("the stored session key has no {name}"))
}

async fn create() -> Result<JsValue, String> {
    let algorithm = Object::new();
    Reflect::set(&algorithm, &"name".into(), &ALGORITHM.into())
        .map_err(|error| format!("{error:?}"))?;
    Reflect::set(&algorithm, &"namedCurve".into(), &CURVE.into())
        .map_err(|error| format!("{error:?}"))?;
    let usages = Array::of1(&"sign".into());
    let promise = subtle()?
        .generate_key_with_object(&algorithm, false, &usages)
        .map_err(|error| format!("{error:?}"))?;
    let pair = JsFuture::from(promise)
        .await
        .map_err(|error| format!("{error:?}"))?;
    let stored = Object::new();
    for name in ["privateKey", "publicKey"] {
        let key = field(&pair, name)?;
        Reflect::set(&stored, &JsValue::from_str(name), &key)
            .map_err(|error| format!("{error:?}"))?;
    }
    Ok(stored.into())
}

/// A new session key for the sign-in that certifies it.
///
/// # Errors
/// Reports a browser that cannot create or keep the key. That failure is logged
/// once and has no fallback: without the key the session cannot act.
pub async fn generate() -> Result<JsValue, String> {
    let outcome = create().await;
    outcome.map_err(|error| {
        LOGGED.with(|logged| {
            if !logged.replace(true) {
                web_sys::console::error_1(&JsValue::from_str(&format!(
                    "looklab: this browser cannot keep a session key: {error}"
                )));
            }
        });
        error
    })
}

/// Stores the key a sign-in just certified, replacing any earlier one.
///
/// # Errors
/// Reports a browser that cannot keep the key.
pub async fn store(pair: &JsValue) -> Result<(), String> {
    idb::put_session_key(pair).await
}

/// The key a session was signed in with, if this browser still has it.
///
/// # Errors
/// Reports a missing key, which reads as a signed-out browser.
pub async fn pair() -> Result<JsValue, String> {
    idb::session_key()
        .await?
        .ok_or_else(|| "no session key is stored".to_owned())
}

/// Forgets the key. The next sign-in creates a new one.
pub async fn clear() {
    let _ = idb::remove_session_key().await;
}

/// The 65-byte uncompressed public point certified at sign-in.
///
/// # Errors
/// Reports a missing or unexportable key.
pub async fn public_key_of(pair: &JsValue) -> Result<SessionPublicKey, String> {
    let key = field(pair, "publicKey")?;
    let promise = subtle()?
        .export_key("raw", &key)
        .map_err(|error| format!("{error:?}"))?;
    let exported = JsFuture::from(promise)
        .await
        .map_err(|error| format!("{error:?}"))?;
    let bytes = Uint8Array::new(&exported).to_vec();
    SessionPublicKey::from_slice(&bytes).ok_or_else(|| "the public key is not 65 bytes".to_owned())
}

/// Signs the 32-byte value a request is authorized over.
///
/// # Errors
/// Reports a missing key or a failed signature.
pub async fn sign(value: &[u8; 32]) -> Result<SessionSignature, String> {
    let pair = pair().await?;
    let key = field(&pair, "privateKey")?;
    let algorithm = Object::new();
    Reflect::set(&algorithm, &"name".into(), &ALGORITHM.into())
        .map_err(|error| format!("{error:?}"))?;
    Reflect::set(&algorithm, &"hash".into(), &HASH.into()).map_err(|error| format!("{error:?}"))?;
    let data = Uint8Array::from(&value[..]);
    let promise = subtle()?
        .sign_with_object_and_buffer_source(&algorithm, &key, &data)
        .map_err(|error| format!("{error:?}"))?;
    let signature = JsFuture::from(promise)
        .await
        .map_err(|error| format!("{error:?}"))?;
    let bytes = Uint8Array::new(&signature).to_vec();
    SessionSignature::from_slice(&bytes).ok_or_else(|| "the signature is not 64 bytes".to_owned())
}
