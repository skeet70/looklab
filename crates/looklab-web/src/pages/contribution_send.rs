// SPDX-License-Identifier: AGPL-3.0-or-later
//! One locally approved contribution, delivered through bounded server sends.
//!
//! The prepared samples and canonical batch manifests are immutable once the
//! journal is committed. Only the server receipts can settle an ambiguous send.

use std::collections::{BTreeMap, BTreeSet};

use leptos::prelude::*;
use looklab_upload::{
    AttestationHash, Challenge, DEFAULT_MAX_ATTESTATIONS, DEFAULT_MAX_BATCHES, ManifestHash, Nonce,
    RenderClass, SendManifestHash, SendState, SendStatus,
};
use looklab_wasm::prep::{ModuleFunction, default_pow};
use looklab_wasm::{
    EncodeEnvelopeRequest, GroupSettings, ManualConfirmationEnvelope, PowParamsSpec,
    PreparedImageView, build_manifest_request, build_send_manifest_request,
    decode_build_manifest_reply, decode_build_send_manifest_reply, decode_encode_reply,
    decode_pow_reply, encode_envelope_request, module_fn_id, solve_pow_request,
};
use serde::{Deserialize, Serialize};
use wasm_bindgen_futures::JsFuture;

use super::contribute::{BatchId, SentSummary};
use crate::files::ContributionDraftStore;
use crate::webauthn::{self, SendSession};
use crate::worker::{PrepWorker, WorkerFailure};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct ApprovedBatch {
    pub(super) id: BatchId,
    #[serde(default = "legacy_upload_version")]
    version: u16,
    hash: ManifestHash,
    manifest: Vec<u8>,
    body: String,
    renders: usize,
    monochrome: bool,
    with_serial: bool,
    captures: Vec<[u8; 16]>,
    receipt: Option<String>,
}

fn legacy_upload_version() -> u16 {
    5
}

impl ApprovedBatch {
    pub(super) async fn build(
        worker: &mut PrepWorker,
        id: BatchId,
        settings: &GroupSettings,
        images: &[PreparedImageView],
        with_serial: bool,
    ) -> Result<Self, String> {
        if worker.should_recycle() {
            *worker = PrepWorker::spawn()?;
        }
        // The manifest is independent of the nonce; only the challenge changes.
        let request =
            build_manifest_request(settings, images, [0; 32]).map_err(|error| error.to_string())?;
        let reply = worker
            .call(module_fn_id(ModuleFunction::BuildManifest), request)
            .await
            .map_err(|error| error.message())?;
        let built = decode_build_manifest_reply(&reply.bytes).map_err(|error| error.to_string())?;
        let captures = images
            .iter()
            .filter_map(|image| image.rerender_group)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        Ok(Self {
            id,
            version: built.version,
            hash: built.manifest_hash,
            manifest: built.manifest_bytes,
            body: settings.body.clone(),
            renders: images.len(),
            monochrome: settings.render_class == RenderClass::Monochrome,
            with_serial: with_serial && built.version == 5,
            captures,
            receipt: None,
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct ApprovedConfirmation {
    label: String,
    envelope: ManualConfirmationEnvelope,
    receipt: Option<i64>,
}

impl ApprovedConfirmation {
    fn hash(&self) -> AttestationHash {
        AttestationHash::from_bytes(self.envelope.digest())
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Attempt {
    nonce: Nonce,
    hash: SendManifestHash,
    manifest: Vec<u8>,
    batches: Vec<usize>,
    confirmations: Vec<usize>,
    pow: PowParamsSpec,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct SendJournal {
    credential_id: String,
    batches: Vec<ApprovedBatch>,
    confirmations: Vec<ApprovedConfirmation>,
    partitions: Vec<Vec<usize>>,
    attempt: Option<Attempt>,
}

impl SendJournal {
    pub(super) fn new(
        mut batches: Vec<ApprovedBatch>,
        confirmations: Vec<(String, ManualConfirmationEnvelope)>,
    ) -> Result<Self, String> {
        if batches.is_empty() {
            return Err("No prepared photos are selected.".to_owned());
        }
        // Two identical manifests would collapse to the same member of a send.
        if batches
            .iter()
            .map(|batch| batch.hash)
            .collect::<BTreeSet<_>>()
            .len()
            != batches.len()
        {
            return Err("Two batches have identical prepared contents. Return to Review to check the selection.".to_owned());
        }
        let partitions = partition_batches(&batches);
        for batch in &mut batches {
            batch.captures.clear();
        }
        Ok(Self {
            credential_id: String::new(),
            batches,
            confirmations: confirmations
                .into_iter()
                .map(|(label, envelope)| ApprovedConfirmation {
                    label,
                    envelope,
                    receipt: None,
                })
                .collect(),
            partitions,
            attempt: None,
        })
    }

    pub(super) fn photo_counts(&self) -> (usize, usize) {
        (
            self.batches
                .iter()
                .filter(|batch| batch.receipt.is_some())
                .map(|batch| batch.renders)
                .sum(),
            self.batches.iter().map(|batch| batch.renders).sum(),
        )
    }

    pub(super) fn confirmation_counts(&self) -> (usize, usize) {
        (
            self.confirmations
                .iter()
                .filter(|item| item.receipt.is_some())
                .count(),
            self.confirmations.len(),
        )
    }

    pub(super) fn needs_serial(&self, id: BatchId) -> bool {
        self.batches
            .iter()
            .any(|batch| batch.id == id && batch.with_serial && batch.receipt.is_none())
    }

    pub(super) fn summary(&self) -> SentSummary {
        let received = self.batches.iter().filter(|batch| batch.receipt.is_some());
        SentSummary {
            renders: received.clone().map(|batch| batch.renders).sum(),
            deferred: received
                .clone()
                .filter(|batch| batch.monochrome && batch.version != 6)
                .map(|batch| batch.renders)
                .sum(),
            priority: received
                .clone()
                .filter(|batch| batch.version == 6)
                .map(|batch| batch.renders)
                .sum(),
            cameras: received
                .map(|batch| batch.body.as_str())
                .collect::<BTreeSet<_>>()
                .len(),
        }
    }

    fn next_members(&self) -> (Vec<usize>, Vec<usize>) {
        for partition in &self.partitions {
            let pending = partition
                .iter()
                .copied()
                .filter(|&index| self.batches[index].receipt.is_none())
                .collect::<Vec<_>>();
            if !pending.is_empty() {
                return (pending, Vec::new());
            }
        }
        // Optional declarations have their own bounded sends; failure cannot
        // cancel or re-send photo measurements already received.
        (
            Vec::new(),
            self.confirmations
                .iter()
                .enumerate()
                .filter(|(_, item)| item.receipt.is_none())
                .take(DEFAULT_MAX_ATTESTATIONS)
                .map(|(index, _)| index)
                .collect(),
        )
    }

    fn complete(&self) -> bool {
        self.batches.iter().all(|batch| batch.receipt.is_some())
            && self.confirmations.iter().all(|item| item.receipt.is_some())
    }

    fn check_upload_versions(&self, versions: &[u16]) -> Result<(), String> {
        if self
            .batches
            .iter()
            .any(|batch| batch.receipt.is_none() && !versions.contains(&batch.version))
        {
            return Err("The server doesn't yet accept every selected upload format. Your approved samples are kept locally; resume when the server supports DR-P.".to_owned());
        }
        Ok(())
    }

    fn reconcile(&mut self, status: &SendStatus) -> Result<(), String> {
        if status.credential_id != self.credential_id {
            return Err(
                "Sign in with the profile that approved these samples. Nothing else was sent."
                    .to_owned(),
            );
        }
        let attempt = self
            .attempt
            .as_ref()
            .ok_or_else(|| "No active send to reconcile.".to_owned())?;
        let unestablished = status.batches.is_empty() && status.attestations.is_empty();
        if !unestablished
            && (status.batches.len() != attempt.batches.len()
                || status.attestations.len() != attempt.confirmations.len())
        {
            return Err(
                "The server's send receipt does not match this draft. No new send was started."
                    .to_owned(),
            );
        }
        for &index in &attempt.batches {
            let batch = &mut self.batches[index];
            let remote = status.batches.iter().find(|item| item.hash == batch.hash);
            if !unestablished && remote.is_none() {
                return Err("A batch is missing from the send receipt.".to_owned());
            }
            let received = remote
                .and_then(|item| item.receipt.as_ref())
                .map(|receipt| receipt.contribution_id.clone());
            merge_receipt(&mut batch.receipt, received)?;
        }
        for &index in &attempt.confirmations {
            let item = &mut self.confirmations[index];
            let remote = status
                .attestations
                .iter()
                .find(|remote| remote.hash == item.hash());
            if !unestablished && remote.is_none() {
                return Err("A camera confirmation is missing from the send receipt.".to_owned());
            }
            let received = remote
                .and_then(|remote| remote.receipt.as_ref())
                .map(|receipt| receipt.confirmation_id);
            merge_receipt(&mut item.receipt, received)?;
        }
        Ok(())
    }
}

fn merge_receipt<T: PartialEq>(local: &mut Option<T>, remote: Option<T>) -> Result<(), String> {
    if local.is_some() && *local != remote {
        return Err("The server's receipt could not confirm previously received items. No new send was started.".to_owned());
    }
    *local = remote;
    Ok(())
}

fn partition_batches(batches: &[ApprovedBatch]) -> Vec<Vec<usize>> {
    // Connected components of batches sharing a capture. Keep a component
    // together when it fits; larger components have no additional cap.
    fn root(parents: &mut [usize], mut index: usize) -> usize {
        while parents[index] != index {
            parents[index] = parents[parents[index]];
            index = parents[index];
        }
        index
    }
    let mut parents = (0..batches.len()).collect::<Vec<_>>();
    let mut seen = BTreeMap::new();
    for (index, batch) in batches.iter().enumerate() {
        for capture in &batch.captures {
            if let Some(previous) = seen.insert(*capture, index) {
                let a = root(&mut parents, index);
                let b = root(&mut parents, previous);
                parents[a] = b;
            }
        }
    }
    let mut components = BTreeMap::<usize, Vec<usize>>::new();
    for index in 0..batches.len() {
        components
            .entry(root(&mut parents, index))
            .or_default()
            .push(index);
    }
    let mut partitions = Vec::new();
    let mut current = Vec::new();
    for component in components.into_values() {
        for chunk in component.chunks(DEFAULT_MAX_BATCHES) {
            if current.len() + chunk.len() > DEFAULT_MAX_BATCHES {
                partitions.push(std::mem::take(&mut current));
            }
            current.extend_from_slice(chunk);
        }
    }
    if !current.is_empty() {
        partitions.push(current);
    }
    partitions
}

pub(super) struct SendControl {
    pub(super) journal: RwSignal<Option<SendJournal>>,
    pub(super) message: RwSignal<Option<String>>,
    pub(super) pause: RwSignal<bool>,
    pub(super) reload: RwSignal<bool>,
}

impl SendControl {
    fn paused(&self) -> bool {
        self.pause.try_get_untracked().unwrap_or(true)
    }
    fn say(&self, text: &str) {
        self.message.try_set(Some(text.to_owned()));
    }

    async fn save(
        &self,
        store: &ContributionDraftStore,
        journal: &SendJournal,
        draft: Option<&str>,
    ) -> Result<(), String> {
        let text = serde_json::to_string(journal).map_err(|error| error.to_string())?;
        let write = match draft {
            Some(draft) => store.start_journal(draft, &text),
            None => store.save_journal(&text),
        };
        JsFuture::from(write).await.map_err(|_| "Could not save send progress in this browser. No further batches were sent; keep this draft and try again.".to_owned())?;
        self.journal.try_set(Some(journal.clone()));
        Ok(())
    }
}

async fn new_attempt(worker: &mut PrepWorker, journal: &SendJournal) -> Result<Attempt, String> {
    let (batches, confirmations) = journal.next_members();
    let nonce = webauthn::fetch_nonce().await?;
    journal.check_upload_versions(&nonce.upload_versions)?;
    let hashes = batches
        .iter()
        .map(|&index| journal.batches[index].hash)
        .collect();
    let attestations = confirmations
        .iter()
        .map(|&index| journal.confirmations[index].hash())
        .collect();
    let request = build_send_manifest_request(nonce.nonce, hashes, attestations)
        .map_err(|error| error.to_string())?;
    let reply = worker
        .call(module_fn_id(ModuleFunction::BuildSendManifest), request)
        .await
        .map_err(|error| error.message())?;
    let send = decode_build_send_manifest_reply(&reply.bytes).map_err(|error| error.to_string())?;
    let pow = nonce.pow.map_or_else(default_pow, |pow| PowParamsSpec {
        memory_kib: pow.memory_kib,
        iterations: pow.iterations,
        difficulty_bits_per_image: pow.difficulty_bits_per_image,
    });
    Ok(Attempt {
        nonce: Nonce::from_bytes(nonce.nonce),
        hash: send.send_manifest_hash,
        manifest: send.send_manifest_bytes,
        batches,
        confirmations,
        pow,
    })
}

async fn status(session: &SendSession, attempt: &Attempt) -> Result<SendStatus, String> {
    session.status(&attempt.nonce, &attempt.hash).await.map_err(|error| format!("Couldn't check what was received. Resume to check again; no uncertain batch was moved to a new send. {error}"))
}

#[wasm_bindgen::prelude::wasm_bindgen(
    inline_js = "export function sendWait(ms) { return new Promise(resolve => setTimeout(resolve, ms)); }"
)]
extern "C" {
    #[wasm_bindgen::prelude::wasm_bindgen(js_name = sendWait)]
    fn send_wait(ms: i32) -> js_sys::Promise;
}

/// `Ok(true)` means every selected item has a durable receipt; `Ok(false)` is
/// an explicit pause. On any ambiguous failure the active attempt remains.
/// The payload accessor never resamples; it returns the prepared bytes and the
/// original consented serial, if any, from the local draft.
pub(super) async fn drive(
    session: &SendSession,
    store: &ContributionDraftStore,
    control: &SendControl,
    mut journal: SendJournal,
    mut draft: Option<String>,
    payload: impl AsyncFn(BatchId, bool) -> Result<(Vec<Vec<u8>>, Option<Vec<u8>>), String>,
) -> Result<bool, String> {
    let mut worker = PrepWorker::spawn()?;
    'sends: while !journal.complete() {
        if control.paused() {
            return Ok(false);
        }
        if worker.should_recycle() {
            worker = PrepWorker::spawn()?;
        }
        let fresh = journal.attempt.is_none();
        if fresh {
            journal.attempt = Some(new_attempt(&mut worker, &journal).await?);
        }
        let attempt = journal.attempt.clone().expect("active send");
        control.say("Checking what was received…");
        let remote = status(session, &attempt).await?;
        if fresh
            && (!remote.batches.is_empty()
                || !remote.attestations.is_empty()
                || remote.state != SendState::Open)
        {
            return Err(
                "The new send could not be opened. Try again; nothing was sent under this nonce."
                    .to_owned(),
            );
        }
        if journal.credential_id.is_empty() {
            journal.credential_id.clone_from(&remote.credential_id);
        }
        journal.reconcile(&remote)?;
        if remote.state == SendState::Withdrawn {
            control.save(store, &journal, draft.as_deref()).await?;
            return Err("This send was withdrawn. Its remaining items will not be resent. Discard the unsent remainder to finish.".to_owned());
        }
        if remote.state == SendState::Terminal {
            if attempt
                .confirmations
                .iter()
                .any(|&index| journal.confirmations[index].receipt.is_none())
            {
                control.save(store, &journal, draft.as_deref()).await?;
                return Err("A previous optional confirmation has expired without a confirmed receipt. Discard the unsent remainder and confirm it again explicitly on the camera page.".to_owned());
            }
            journal.attempt = None;
            control.save(store, &journal, draft.as_deref()).await?;
            draft = None;
            continue;
        }
        control.save(store, &journal, draft.as_deref()).await?;
        draft = None;
        if control.paused() {
            return Ok(false);
        }
        if !fresh {
            let nonce = webauthn::fetch_nonce().await?;
            journal.check_upload_versions(&nonce.upload_versions)?;
        }
        if remote.expires_in_seconds == 0 {
            let _ = JsFuture::from(send_wait(1100)).await;
            continue;
        }
        let deadline = js_sys::Date::now() + remote.expires_in_seconds.saturating_mul(1000) as f64;
        let signature = session
            .sign_challenge(Challenge::for_send(&attempt.nonce, &attempt.hash).as_bytes())
            .await?;
        for &index in &attempt.batches {
            if journal.batches[index].receipt.is_some() {
                continue;
            }
            if control.paused() {
                return Ok(false);
            }
            if worker.should_recycle() {
                worker = PrepWorker::spawn()?;
            }
            control.say("Preparing and sending your samples (this keeps spam out)…");
            let batch = &journal.batches[index];
            let remaining = deadline - js_sys::Date::now();
            if remaining <= 0.0 {
                continue 'sends;
            }
            let pow_request = solve_pow_request(
                *Challenge::new(&attempt.nonce, &batch.hash).as_bytes(),
                u32::try_from(batch.renders)
                    .map_err(|_| "Too many images in a batch.".to_owned())?,
                attempt.pow,
                0,
            )
            .map_err(|error| error.to_string())?;
            let reply = match worker.solve_pow(pow_request, remaining.min(f64::from(i32::MAX)) as i32).await {
                Ok(reply) => reply,
                Err(WorkerFailure::Timeout) => continue 'sends,
                Err(WorkerFailure::Trap) => return Err("Preparing the send stopped with a browser error. Reload to resume the same prepared samples.".to_owned()),
                Err(error) => return Err(error.message()),
            };
            let pow = decode_pow_reply(&reply.bytes)
                .map_err(|error| error.to_string())?
                .solutions;
            if control.paused() {
                return Ok(false);
            }
            let (blobs, serial) = payload(batch.id, batch.with_serial).await?;
            let request = encode_envelope_request(EncodeEnvelopeRequest {
                version: batch.version,
                nonce: attempt.nonce,
                send_manifest_bytes: attempt.manifest.clone(),
                manifest_bytes: batch.manifest.clone(),
                session_signature: signature,
                pow,
                serial,
                blobs,
            });
            let reply = worker
                .call(module_fn_id(ModuleFunction::EncodeEnvelope), request)
                .await
                .map_err(|error| error.message())?;
            let encoded = decode_encode_reply(&reply.bytes).map_err(|error| error.to_string())?;
            if encoded.manifest_hash != batch.hash || encoded.send_manifest_hash != attempt.hash {
                return Err("Prepared samples no longer match the approved draft. No changed batch was sent.".to_owned());
            }
            if control.paused() {
                return Ok(false);
            }
            match session.upload_envelope(encoded.envelope).await {
                Ok(reply) => {
                    journal.batches[index].receipt = Some(reply.contribution_id);
                    control.save(store, &journal, None).await?;
                }
                Err(error) => {
                    control.say("Checking what was received…");
                    let remote = status(session, &attempt).await?;
                    journal.reconcile(&remote)?;
                    control.save(store, &journal, None).await?;
                    if remote.state == SendState::Withdrawn {
                        continue 'sends;
                    }
                    if journal.batches[index].receipt.is_some() {
                        continue 'sends;
                    }
                    if error.requires_reload() {
                        control.reload.try_set(true);
                    }
                    if error.is_rate_limited() {
                        control.say("Waiting for the server's contribution rate limit…");
                        let _ = JsFuture::from(send_wait(5000)).await;
                        continue 'sends;
                    }
                    if error.is_nonce_expired() && remote.state == SendState::Terminal {
                        continue 'sends;
                    }
                    return Err(error.message());
                }
            }
        }
        for &index in &attempt.confirmations {
            if journal.confirmations[index].receipt.is_some() {
                continue;
            }
            if control.paused() {
                return Ok(false);
            }
            if deadline <= js_sys::Date::now() {
                continue 'sends;
            }
            let confirmation = &journal.confirmations[index];
            control.say("Recording optional camera confirmations…");
            let body = confirmation
                .envelope
                .request_body(attempt.nonce.as_bytes(), signature, &attempt.manifest)
                .map_err(|error| error.to_string())?;
            let result = session.submit_manual_confirmation(&body).await;
            control.say("Checking what was received…");
            let remote = status(session, &attempt).await?;
            journal.reconcile(&remote)?;
            control.save(store, &journal, None).await?;
            if remote.state == SendState::Withdrawn {
                continue 'sends;
            }
            if journal.confirmations[index].receipt.is_none() {
                return Err(format!(
                    "Your photos were received. The optional camera confirmation for {} could not be recorded: {}. You can discard the unsent remainder and confirm settings separately from the camera page.",
                    journal.confirmations[index].label,
                    result
                        .err()
                        .unwrap_or_else(|| "The receipt was not confirmed.".to_owned())
                ));
            }
        }
        journal.attempt = None;
        control.save(store, &journal, None).await?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(index: usize, captures: Vec<[u8; 16]>) -> ApprovedBatch {
        let mut hash = [0; 32];
        hash[..8].copy_from_slice(&(index as u64).to_le_bytes());
        ApprovedBatch {
            id: BatchId(index as u64),
            version: 5,
            hash: ManifestHash::from_bytes(hash),
            manifest: vec![],
            body: "fujifilm/x100vi".to_owned(),
            renders: 2,
            monochrome: false,
            with_serial: false,
            captures,
            receipt: None,
        }
    }

    #[test]
    fn capability_checks_all_outstanding_batches_not_only_the_first_partition() {
        let ordinary = batch(0, vec![]);
        let mut priority = batch(1, vec![]);
        priority.version = 6;
        let mut journal = SendJournal::new(vec![ordinary, priority], vec![]).unwrap();
        assert!(journal.check_upload_versions(&[5]).is_err());
        assert!(journal.check_upload_versions(&[5, 6]).is_ok());
        journal.batches[1].receipt = Some("already received".to_owned());
        assert!(journal.check_upload_versions(&[5]).is_ok());
    }

    #[test]
    fn a_390_batch_drop_partitions_without_losing_capture_links() {
        let batches = (0..390)
            .map(|index| batch(index, vec![[index.div_euclid(20) as u8; 16]]))
            .collect::<Vec<_>>();
        let partitions = partition_batches(&batches);
        assert!(
            partitions
                .iter()
                .all(|part| part.len() <= DEFAULT_MAX_BATCHES)
        );
        let mut seen = partitions.iter().flatten().copied().collect::<Vec<_>>();
        seen.sort_unstable();
        assert_eq!(seen, (0..390).collect::<Vec<_>>());
        for start in (0..390).step_by(20) {
            let part = partitions
                .iter()
                .find(|part| part.contains(&start))
                .unwrap();
            assert!((start..(start + 20).min(390)).all(|index| part.contains(&index)));
        }
        let connected = (0..390)
            .map(|index| batch(index, vec![[1; 16]]))
            .collect::<Vec<_>>();
        let partitions = partition_batches(&connected);
        assert_eq!(
            partitions.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![64, 64, 64, 64, 64, 64, 6]
        );
    }

    #[test]
    fn previously_received_members_are_never_repartitioned() {
        let mut journal = SendJournal::new(
            (0..65).map(|index| batch(index, vec![])).collect(),
            Vec::new(),
        )
        .unwrap();
        for (index, batch) in journal.batches[..64].iter_mut().enumerate() {
            batch.receipt = Some(format!("id-{index}"));
        }
        assert_eq!(journal.next_members().0, vec![64]);
        assert_eq!(journal.photo_counts(), (128, 130));
        assert_eq!(journal.summary().renders, 128);
        journal.batches[0].monochrome = true;
        assert_eq!(journal.summary().deferred, 2);
        assert_eq!(journal.summary().cameras, 1);
        journal.batches[64].receipt = Some("id-64".to_owned());
        assert!(journal.complete());
        assert_eq!(journal.summary().renders, 130);
    }

    #[test]
    fn lost_reply_and_expiry_reconcile_the_original_attempt_before_repartitioning() {
        use looklab_upload::{SendBatchReceipt, SendBatchStatus};
        let mut journal = SendJournal::new(
            (0..65).map(|index| batch(index, vec![])).collect(),
            Vec::new(),
        )
        .unwrap();
        journal.credential_id = "owner".to_owned();
        journal.attempt = Some(Attempt {
            nonce: Nonce::from_bytes([9; 32]),
            hash: SendManifestHash::from_bytes([8; 32]),
            manifest: vec![1],
            batches: (0..64).collect(),
            confirmations: Vec::new(),
            pow: default_pow(),
        });
        let mut remote = SendStatus {
            credential_id: "owner".to_owned(),
            state: SendState::Open,
            expires_in_seconds: 10,
            batches: journal.batches[..64]
                .iter()
                .enumerate()
                .map(|(index, batch)| SendBatchStatus {
                    hash: batch.hash,
                    receipt: (index == 0).then(|| SendBatchReceipt {
                        contribution_id: "committed".to_owned(),
                        received_at: 42,
                    }),
                })
                .collect(),
            attestations: Vec::new(),
        };
        journal.reconcile(&remote).unwrap();
        let mut resumed: SendJournal =
            serde_json::from_str(&serde_json::to_string(&journal).unwrap()).unwrap();
        assert_eq!(resumed.photo_counts(), (2, 130));
        remote.credential_id = "different".to_owned();
        assert!(resumed.reconcile(&remote).is_err());
        remote.credential_id = "owner".to_owned();
        remote.state = SendState::Terminal;
        remote.expires_in_seconds = 0;
        resumed.reconcile(&remote).unwrap();
        resumed.attempt = None;
        assert_eq!(resumed.next_members().0, (1..64).collect::<Vec<_>>());
    }

    #[test]
    fn a_missing_or_disagreeing_receipt_does_not_erase_progress() {
        let mut local = Some("accepted".to_owned());
        assert!(merge_receipt(&mut local, None).is_err());
        assert!(merge_receipt(&mut local, Some("different".to_owned())).is_err());
        assert_eq!(local.as_deref(), Some("accepted"));
        merge_receipt(&mut local, Some("accepted".to_owned())).unwrap();
    }
}
