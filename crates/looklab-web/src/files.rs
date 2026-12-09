// SPDX-License-Identifier: AGPL-3.0-or-later
//! Local file reading and download ([docs/06 §7](../../../docs/06-privacy-and-payload.md)).

use js_sys::Uint8Array;
use looklab_prep::{FileKind, LocalImageKey, RawFormat};
use looklab_wasm::MetadataFile;
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Blob, BlobPropertyBag, File, HtmlAnchorElement, Url};

/// Immutable prepared samples, held outside the WASM linear heap.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PreparedBlob {
    #[cfg(target_arch = "wasm32")]
    inner: Blob,
    #[cfg(not(target_arch = "wasm32"))]
    inner: std::rc::Rc<Vec<u8>>,
}

impl PreparedBlob {
    pub(crate) fn from_bytes(bytes: Vec<u8>) -> Result<Self, String> {
        #[cfg(target_arch = "wasm32")]
        let inner = {
            let parts = js_sys::Array::new();
            parts.push(&Uint8Array::from(bytes.as_slice()));
            drop(bytes);
            Blob::new_with_u8_array_sequence(&parts).map_err(|error| format!("{error:?}"))?
        };
        #[cfg(not(target_arch = "wasm32"))]
        let inner = std::rc::Rc::new(bytes);
        Ok(Self { inner })
    }

    pub(crate) async fn bytes(&self) -> Result<Vec<u8>, String> {
        #[cfg(target_arch = "wasm32")]
        {
            let buffer = JsFuture::from(self.inner.array_buffer())
                .await
                .map_err(|error| format!("{error:?}"))?;
            Ok(Uint8Array::new(&buffer).to_vec())
        }
        #[cfg(not(target_arch = "wasm32"))]
        Ok(self.inner.as_ref().clone())
    }

    pub(crate) fn len(&self) -> usize {
        #[cfg(target_arch = "wasm32")]
        {
            self.inner.size() as usize
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.inner.len()
        }
    }
}

/// A selected file, backed by the browser's `File` or a stored draft `Blob`.
#[derive(Clone)]
pub struct LocalFile {
    name: String,
    blob: Blob,
    size: u64,
}

impl LocalFile {
    fn from_file(file: File) -> Self {
        let name = file.name();
        let blob: Blob = file.unchecked_into();
        let size = blob.size() as u64;
        Self { name, blob, size }
    }

    fn from_blob(name: String, blob: Blob) -> Self {
        let size = blob.size() as u64;
        Self { name, blob, size }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn is_jpeg(&self) -> bool {
        LocalImageKey::new(&self.name).is_some_and(|key| key.kind() == FileKind::Jpeg)
    }

    /// # Errors
    /// Reports a file the browser cannot read.
    pub async fn bytes(&self) -> Result<Vec<u8>, String> {
        let buffer = JsFuture::from(self.blob.array_buffer())
            .await
            .map_err(|error| format!("{}: {error:?}", self.name))?;
        Ok(Uint8Array::new(&buffer).to_vec())
    }

    fn blob(&self) -> &Blob {
        &self.blob
    }
}

pub(crate) fn selected_files(selected: Vec<File>) -> Vec<LocalFile> {
    selected.into_iter().map(LocalFile::from_file).collect()
}

pub(crate) fn camera_originals_accept_attribute() -> String {
    const JPEG: &str = ".jpg,.jpeg";
    let capacity = JPEG.len()
        + RawFormat::ALL
            .iter()
            .map(|format| format.extension().len() + 2)
            .sum::<usize>();
    let mut accept = String::with_capacity(capacity);
    for format in RawFormat::ALL {
        accept.push('.');
        accept.push_str(format.extension());
        accept.push(',');
    }
    accept.push_str(JPEG);
    accept
}

/// One file's bytes are live at a time.
pub(crate) async fn scan_metadata(
    files: &[LocalFile],
    mut progress: impl FnMut(usize, usize),
) -> Result<Vec<MetadataFile>, String> {
    let mut scanned = Vec::with_capacity(files.len());
    progress(0, files.len());
    let _ = JsFuture::from(crate::ui::yield_browser()).await;
    for (index, file) in files.iter().enumerate() {
        let bytes = file.bytes().await?;
        scanned.push(MetadataFile::new(file.name.clone(), &bytes));
        progress(index + 1, files.len());
        // Cached small files may otherwise keep the browser in microtasks.
        if (index + 1) % 8 == 0 {
            let _ = JsFuture::from(crate::ui::yield_browser()).await;
        }
    }
    Ok(scanned)
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(crate) struct DraftFileKey(u32);

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct DraftFile {
    pub name: String,
    pub key: DraftFileKey,
}

#[wasm_bindgen(inline_js = r#"
const GUARD_PREFIX = "looklab-contribution-consent-guard-";

function guardToken() {
    return globalThis.crypto.randomUUID();
}

function isGuardToken(value) {
    return /^[0-9a-z-]{8,}$/i.test(value);
}

export class ContributionDraftStore {
    constructor() {
        this.queue = Promise.resolve();
        this.revision = 0;
        this.pending = null;
        this.timer = null;
        this.held = false;
        this.closed = false;
        this.claimPromise = null;
        this.lockRequest = null;
        this.unlock = null;
        this.releasePromise = null;
        this.journalPresent = false;
        this.preparedNext = null;
        this.guardKeys = new Set();
        this.guardBroken = false;
        this.guardMalformed = false;
        this.database = new Promise((resolve, reject) => {
            const request = indexedDB.open("looklab-contribution-drafts", 1);
            request.onupgradeneeded = () => request.result.createObjectStore("entries");
            request.onsuccess = () => resolve(request.result);
            request.onerror = () => reject(request.error);
        });
        this.database.catch(() => {});
    }
    claim() {
        if (this.closed) return Promise.reject(new Error("Local contribution draft is closed"));
        if (this.claimPromise) return this.claimPromise;
        if (!globalThis.navigator?.locks?.request) {
            return Promise.reject(new Error("This browser cannot lock the local contribution draft"));
        }
        this.claimPromise = new Promise((resolve, reject) => {
            try {
                this.lockRequest = navigator.locks.request(
                    "looklab-contribution-draft",
                    { mode: "exclusive", ifAvailable: true },
                    lock => {
                        if (!lock || this.closed) {
                            resolve(false);
                            return;
                        }
                        const hold = new Promise(release => { this.unlock = release; });
                        this.held = true;
                        this.loadGuard();
                        resolve(true);
                        return hold;
                    }
                );
                this.lockRequest.catch(error => reject(error));
            } catch (error) {
                reject(error);
            }
        });
        return this.claimPromise;
    }
    release() {
        if (this.releasePromise) return this.releasePromise;
        this.flush();
        this.closed = true;
        this.releasePromise = this.queue.then(async () => {
            this.held = false;
            if (this.unlock) this.unlock();
            if (this.lockRequest) await this.lockRequest.catch(() => {});
            // Do not leave a stale database connection around after navigation.
            this.database.then(database => database.close()).catch(() => {});
        });
        return this.releasePromise;
    }
    loadGuard() {
        try {
            for (let index = 0; index < localStorage.length; index += 1) {
                const key = localStorage.key(index);
                if (key !== null && key.startsWith(GUARD_PREFIX)) {
                    this.guardKeys.add(key);
                    if (!isGuardToken(key.slice(GUARD_PREFIX.length))) {
                        this.guardMalformed = true;
                    }
                }
            }
        } catch {
            this.guardBroken = true;
        }
        try {
            const probe = GUARD_PREFIX + guardToken();
            localStorage.setItem(probe, "1");
            localStorage.removeItem(probe);
        } catch {
            this.guardBroken = true;
        }
    }
    guardStatus() {
        if (!this.held || this.closed) return "unavailable";
        if (this.guardBroken || this.guardMalformed) return "unavailable";
        return this.guardKeys.size > 0 ? "pending" : "clear";
    }
    guardConsent() {
        if (!this.held || this.closed || this.journalPresent) return false;
        try {
            const key = GUARD_PREFIX + guardToken();
            localStorage.setItem(key, "1");
            this.guardKeys.add(key);
            this.guardBroken = false;
            this.guardMalformed = false;
            return true;
        } catch {
            this.guardBroken = true;
            return false;
        }
    }
    settleGuard(keys) {
        for (const key of keys) {
            try {
                localStorage.removeItem(key);
            } catch {
                this.guardBroken = true;
                return;
            }
            this.guardKeys.delete(key);
        }
        this.guardBroken = false;
        this.guardMalformed = false;
        for (const key of this.guardKeys) {
            if (!isGuardToken(key.slice(GUARD_PREFIX.length))) {
                this.guardMalformed = true;
                break;
            }
        }
    }
    enqueue(operation) {
        if (!this.held || this.closed) {
            return Promise.reject(new Error("Local contribution draft is not locked by this tab"));
        }
        const result = this.queue.then(operation);
        this.queue = result.catch(() => {});
        return result;
    }
    async transaction(mode, operation) {
        const database = await this.database;
        return new Promise((resolve, reject) => {
            const transaction = database.transaction("entries", mode);
            let failure;
            const abort = error => {
                failure = error;
                try { transaction.abort(); } catch {}
            };
            let value;
            transaction.oncomplete = () => resolve(value);
            transaction.onerror = () => abort(transaction.error);
            transaction.onabort = () => reject(failure ?? transaction.error ?? new Error("IndexedDB transaction aborted"));
            try {
                const request = operation(transaction.objectStore("entries"), abort);
                if (request) request.onsuccess = () => { value = request.result; };
            } catch (error) {
                abort(error);
            }
        });
    }
    guardedWrite(requireJournal, operation) {
        return this.transaction("readwrite", (store, abort) => {
            const request = store.get("send");
            request.onsuccess = () => {
                try {
                    const exists = request.result !== undefined;
                    if (exists !== requireJournal) {
                        throw new Error(exists ? "A send journal is already active" : "No active send journal");
                    }
                    operation(store, abort);
                } catch (error) {
                    abort(error);
                }
            };
        });
    }
    cancelPending() {
        this.preparedNext = null;
        this.revision += 1;
        clearTimeout(this.timer);
        this.pending = null;
    }
    replaceFiles(files) {
        this.cancelPending();
        return this.enqueue(() => this.guardedWrite(false, store => {
            // A failed write (including quota failure) preserves the old draft.
            store.clear();
            for (const [key, file] of files) store.put(file, ["file", key]);
        }));
    }
    clearPrepared(store) {
        store.delete("prepared");
        store.delete(IDBKeyRange.bound(["prepared-group", 0], ["prepared-group", 0xffffffff]));
    }
    schedule(text, retainPrepared) {
        if (!this.held || this.closed || this.journalPresent) return;
        const revision = ++this.revision;
        this.pending = { text, revision, retainPrepared };
        clearTimeout(this.timer);
        if (retainPrepared) {
            this.timer = setTimeout(() => this.flush(), 300);
        } else {
            this.flush();
        }
    }
    flush() {
        if (!this.held || this.closed) return;
        clearTimeout(this.timer);
        const pending = this.pending;
        this.pending = null;
        if (!pending) return;
        const keys = this.guardBroken ? [] : [...this.guardKeys];
        const settles = !pending.retainPrepared && keys.length > 0;
        this.enqueue(() => {
            if (pending.revision !== this.revision) return;
            return this.guardedWrite(false, store => {
                if (!pending.retainPrepared) this.clearPrepared(store);
                store.put(pending.text, "draft");
            }).then(() => {
                if (!pending.retainPrepared) this.preparedNext = null;
                if (settles) this.settleGuard(keys);
            });
        }).catch(() => {});
    }
    beginPrepared() {
        this.flush();
        return this.enqueue(() => this.guardedWrite(false, store => {
            this.clearPrepared(store);
        }).then(() => { this.preparedNext = 0; }));
    }
    putPreparedGroup(index, bytes) {
        return this.enqueue(() => {
            if (this.preparedNext !== index) throw new Error("Prepared group is out of sequence");
            return this.guardedWrite(false, store => {
                store.put(bytes, ["prepared-group", index]);
            }).then(() => { this.preparedNext += 1; });
        });
    }
    finishPrepared(count, text, draft) {
        return this.enqueue(() => {
            if (this.preparedNext !== count) throw new Error("Prepared groups did not finish");
            return this.guardedWrite(false, store => {
                store.put(text, "prepared");
                store.put(draft, "draft");
            }).then(() => { this.preparedNext = null; });
        });
    }
    // Replace a finished, unsigned snapshot. A numeric source reuses a saved
    // group; bytes denote a newly prepared group. Read moved sources before
    // overwriting anything, and commit the new header and chunks together.
    replacePrepared(oldCount, sources, text, draft) {
        this.flush();
        return this.enqueue(() => this.guardedWrite(false, (store, abort) => {
            const header = store.get("prepared");
            header.onsuccess = () => {
                try {
                    if (JSON.parse(header.result).group_count !== oldCount) {
                        throw new Error("Prepared snapshot changed before retry");
                    }
                    const moved = new Map();
                    let pending = 0;
                    const commit = () => {
                        for (const [index, source] of sources.entries()) {
                            if (typeof source !== "number") {
                                store.put(source, ["prepared-group", index]);
                            } else if (source !== index) {
                                store.put(moved.get(source), ["prepared-group", index]);
                            }
                        }
                        if (sources.length < oldCount) {
                            store.delete(IDBKeyRange.bound(
                                ["prepared-group", sources.length], ["prepared-group", oldCount - 1]));
                        }
                        store.put(text, "prepared");
                        store.put(draft, "draft");
                    };
                    for (const [index, source] of sources.entries()) {
                        if (typeof source !== "number" || source === index) continue;
                        pending++;
                        const request = store.get(["prepared-group", source]);
                        request.onsuccess = () => {
                            try {
                                if (request.result === undefined) throw new Error("Missing prepared group");
                                moved.set(source, request.result);
                                if (--pending === 0) commit();
                            } catch (error) {
                                abort(error);
                            }
                        };
                    }
                    if (pending === 0) commit();
                } catch (error) {
                    abort(error);
                }
            };
        }));
    }
    read(key) {
        return this.enqueue(() => this.transaction("readonly", store => store.get(key)));
    }
    settings() { return this.read("draft"); }
    samples() { return this.read("prepared"); }
    preparedGroup(index) { return this.read(["prepared-group", index]); }
    file(key) { return this.read(["file", key]); }
    journal() {
        return this.read("send").then(value => {
            this.journalPresent = value !== undefined;
            return value;
        });
    }
    startJournal(draft, journal) {
        // Cancel the not-yet-queued debounce, but let earlier queued writes finish.
        clearTimeout(this.timer);
        this.pending = null;
        return this.enqueue(() => this.guardedWrite(false, (store, abort) => {
            const request = store.get("prepared");
            request.onsuccess = () => {
                try {
                    if (request.result === undefined) {
                        throw new Error("Prepared samples must be saved before sending");
                    }
                    store.put(draft, "draft");
                    store.put(journal, "send");
                } catch (error) {
                    abort(error);
                }
            };
        }).then(() => { this.journalPresent = true; }));
    }
    saveJournal(journal) {
        return this.enqueue(() => this.guardedWrite(true, store => { store.put(journal, "send"); }));
    }
    clear() {
        this.cancelPending();
        return this.enqueue(() => this.transaction("readwrite", store => store.clear())
            .then(() => { this.journalPresent = false; }));
    }
}
"#)]
extern "C" {
    #[derive(Clone)]
    pub(crate) type ContributionDraftStore;
    #[wasm_bindgen(constructor)]
    pub(crate) fn new() -> ContributionDraftStore;
    #[wasm_bindgen(method)]
    pub(crate) fn claim(this: &ContributionDraftStore) -> js_sys::Promise;
    #[wasm_bindgen(method)]
    pub(crate) fn release(this: &ContributionDraftStore) -> js_sys::Promise;
    #[wasm_bindgen(method, js_name = guardStatus)]
    pub(crate) fn guard_status(this: &ContributionDraftStore) -> String;
    #[wasm_bindgen(method, js_name = guardConsent)]
    pub(crate) fn guard_consent(this: &ContributionDraftStore) -> bool;
    #[wasm_bindgen(method, js_name = replaceFiles)]
    pub(crate) fn replace_files(this: &ContributionDraftStore, files: &JsValue) -> js_sys::Promise;
    #[wasm_bindgen(method)]
    pub(crate) fn schedule(this: &ContributionDraftStore, text: &str, retain_prepared: bool);
    #[wasm_bindgen(method)]
    pub(crate) fn flush(this: &ContributionDraftStore);
    #[wasm_bindgen(method, js_name = beginPrepared)]
    pub(crate) fn begin_prepared(this: &ContributionDraftStore) -> js_sys::Promise;
    #[wasm_bindgen(method, js_name = putPreparedGroup)]
    pub(crate) fn put_prepared_group(
        this: &ContributionDraftStore,
        index: u32,
        bytes: &Uint8Array,
    ) -> js_sys::Promise;
    #[wasm_bindgen(method, js_name = finishPrepared)]
    pub(crate) fn finish_prepared(
        this: &ContributionDraftStore,
        count: u32,
        text: &str,
        draft: &str,
    ) -> js_sys::Promise;
    #[wasm_bindgen(method, js_name = replacePrepared)]
    pub(crate) fn replace_prepared(
        this: &ContributionDraftStore,
        old_count: u32,
        sources: &js_sys::Array,
        text: &str,
        draft: &str,
    ) -> js_sys::Promise;
    #[wasm_bindgen(method)]
    pub(crate) fn settings(this: &ContributionDraftStore) -> js_sys::Promise;
    #[wasm_bindgen(method)]
    pub(crate) fn samples(this: &ContributionDraftStore) -> js_sys::Promise;
    #[wasm_bindgen(method, js_name = preparedGroup)]
    pub(crate) fn prepared_group(this: &ContributionDraftStore, index: u32) -> js_sys::Promise;
    #[wasm_bindgen(method)]
    pub(crate) fn file(this: &ContributionDraftStore, key: u32) -> js_sys::Promise;
    #[wasm_bindgen(method)]
    pub(crate) fn journal(this: &ContributionDraftStore) -> js_sys::Promise;
    #[wasm_bindgen(method, js_name = startJournal)]
    pub(crate) fn start_journal(
        this: &ContributionDraftStore,
        draft: &str,
        journal: &str,
    ) -> js_sys::Promise;
    #[wasm_bindgen(method, js_name = saveJournal)]
    pub(crate) fn save_journal(this: &ContributionDraftStore, journal: &str) -> js_sys::Promise;
    #[wasm_bindgen(method)]
    pub(crate) fn clear(this: &ContributionDraftStore) -> js_sys::Promise;
}

impl ContributionDraftStore {
    pub(crate) fn stored_file(&self, file: &DraftFile) -> js_sys::Promise {
        self.file(file.key.0)
    }
}

/// Synchronous state of a withdrawn B&W consent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConsentGuard {
    Clear,
    Pending,
    Unavailable,
}

impl ConsentGuard {
    pub(crate) fn of(status: &str) -> Self {
        match status {
            "clear" => Self::Clear,
            "pending" => Self::Pending,
            _ => Self::Unavailable,
        }
    }
}

pub(crate) fn draft_file_entries(
    files: &[LocalFile],
) -> Result<(Vec<DraftFile>, js_sys::Array), String> {
    let entries = js_sys::Array::new();
    let references = files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            let key =
                u32::try_from(index).map_err(|_| "Too many files for a local draft.".to_owned())?;
            let entry = js_sys::Array::new();
            entry.push(&JsValue::from(key));
            entry.push(&JsValue::from(file.blob().clone()));
            entries.push(&entry);
            Ok(DraftFile {
                name: file.name.clone(),
                key: DraftFileKey(key),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok((references, entries))
}

pub(crate) async fn read_draft_file(
    pending: js_sys::Promise,
    file: &DraftFile,
) -> Result<LocalFile, String> {
    let value = JsFuture::from(pending)
        .await
        .map_err(|error| format!("{error:?}"))?;
    if value.is_undefined() || value.is_null() {
        return Err(
            "The local draft's files are no longer available. Add your originals again.".to_owned(),
        );
    }
    let blob = if value.is_instance_of::<Blob>() {
        value.unchecked_into::<Blob>()
    } else {
        let bytes = value
            .dyn_into::<Uint8Array>()
            .map_err(|_| "The local draft's files are no longer available.".to_owned())?;
        let parts = js_sys::Array::new();
        parts.push(&JsValue::from(bytes));
        let options = BlobPropertyBag::new();
        options.set_type("application/octet-stream");
        Blob::new_with_u8_array_sequence_and_options(&parts, &options)
            .map_err(|error| format!("{error:?}"))?
    };
    Ok(LocalFile::from_blob(file.name.clone(), blob))
}

/// The 8.3 download name suggested for a look's card file.
pub fn card_filename(slug: &str) -> String {
    let stem: String = slug
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .map(|character| character.to_ascii_uppercase())
        .take(8)
        .collect();
    let stem = if stem.is_empty() {
        "LOOK".to_owned()
    } else {
        stem
    };
    format!("{stem}.LLK")
}

/// # Errors
/// Reports a browser that cannot create a download.
pub fn download(name: &str, bytes: &[u8], media_type: &str) -> Result<(), String> {
    let window = web_sys::window().ok_or_else(|| "no window".to_owned())?;
    let document = window.document().ok_or_else(|| "no document".to_owned())?;
    let parts = js_sys::Array::new();
    parts.push(&Uint8Array::from(bytes));
    let options = BlobPropertyBag::new();
    options.set_type(media_type);
    let blob = Blob::new_with_u8_array_sequence_and_options(&parts, &options)
        .map_err(|error| format!("{error:?}"))?;
    let url = Url::create_object_url_with_blob(&blob).map_err(|error| format!("{error:?}"))?;
    let anchor = document
        .create_element("a")
        .map_err(|error| format!("{error:?}"))?
        .dyn_into::<HtmlAnchorElement>()
        .map_err(|_| "not an anchor".to_owned())?;
    anchor.set_href(&url);
    anchor.set_download(name);
    anchor.click();
    Url::revoke_object_url(&url).map_err(|error| format!("{error:?}"))
}

#[cfg(test)]
mod tests {
    use super::card_filename;

    #[test]
    fn a_card_name_is_an_8_3_derivative_of_the_slug() {
        assert_eq!(card_filename("provia"), "PROVIA.LLK");
        assert_eq!(card_filename("cold-steel"), "COLDSTEE.LLK");
        assert_eq!(card_filename("classic-negative"), "CLASSICN.LLK");
        assert_eq!(card_filename("!!!"), "LOOK.LLK");
    }
}
