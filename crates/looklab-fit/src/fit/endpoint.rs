// SPDX-License-Identifier: AGPL-3.0-or-later
//! Campaign capture requires all three path/source/ledger variables.
//! Enabled I/O failures fail the fit. Capture performs no objective or operator evaluations.
//! Each top-level fit owns an exclusive directory; nested fits and components have child paths.
//! Accepted states are distinct from terminal states.

use serde::Serialize;

use crate::layout::Layout;
use crate::types::{CertificateOrigin, StationarityCertificate, StationarityReport};

#[derive(Clone, Serialize)]
pub(crate) struct LayoutIdentity {
    total: usize,
    sigma_start: usize,
    sigma_len: usize,
    residual_start: usize,
    residual_len: usize,
    clip: usize,
    response_start: usize,
    response_len: usize,
}

impl LayoutIdentity {
    pub(crate) fn of(layout: &Layout) -> Self {
        Self {
            total: layout.total,
            sigma_start: layout.sigma.start,
            sigma_len: layout.sigma.len(),
            residual_start: layout.residual.start,
            residual_len: layout.residual.len(),
            clip: layout.clip,
            response_start: layout.response.start,
            response_len: layout.response.len(),
        }
    }
}

#[derive(Clone, Serialize)]
pub(crate) struct CertificateSummary {
    origin: &'static str,
    outcome: &'static str,
    termination: Option<&'static str>,
    upper_nats: Option<f64>,
    lower_nats: Option<f64>,
    iterations: Option<usize>,
    relative_residual: Option<f64>,
    dim: Option<usize>,
    residual_coordinates: Option<usize>,
}

pub(crate) fn certificate_summary(report: &StationarityReport) -> CertificateSummary {
    let (outcome, termination, upper_nats, lower_nats) = match report.certificate {
        StationarityCertificate::CertifiedStationary { upper } => {
            ("certified-stationary", None, Some(upper.get()), None)
        }
        StationarityCertificate::CertifiedNonstationary { lower } => {
            ("certified-nonstationary", None, None, Some(lower.get()))
        }
        StationarityCertificate::Unresolved { termination } => {
            ("unresolved", Some(termination.label()), None, None)
        }
    };
    let origin = match report.origin {
        CertificateOrigin::FinalStage => "final-stage",
        CertificateOrigin::PostFitRecertification => "post-fit-recertification",
        CertificateOrigin::RecipeStage => "recipe-stage",
    };
    CertificateSummary {
        origin,
        outcome,
        termination,
        upper_nats,
        lower_nats,
        iterations: report.work.map(|work| work.iterations),
        relative_residual: report.work.and_then(|work| work.relative_residual),
        dim: report.work.map(|work| work.dim),
        residual_coordinates: report.work.map(|work| work.residual_coordinates),
    }
}

#[cfg(all(feature = "synth", not(target_arch = "wasm32")))]
mod native {
    use std::cell::RefCell;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde::Serialize;

    use crate::TrustRadius;
    use crate::layout::Params;
    use crate::types::{FitError, Result, StageLambdas, StationarityReport};

    use super::super::ResidualMask;
    use super::{CertificateSummary, LayoutIdentity, certificate_summary};

    const SCHEMA: &str = "looklab-clip-campaign-endpoint/1";
    const ENDPOINT_ENV: &str = "LOOKLAB_CAMPAIGN_ENDPOINT_DIR";
    const SOURCE_ENV: &str = "LOOKLAB_CAMPAIGN_SOURCE_DIGEST";
    const LEDGER_ENV: &str = "LOOKLAB_CAMPAIGN_LEDGER_PATH";

    thread_local! {
        static SINK: RefCell<Option<Sink>> = const { RefCell::new(None) };
    }

    static FIT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct Sink {
        source_digest: String,
        ledger_path: String,
        error: Option<String>,
        /// The first scope owns the fit; remaining entries are nested children.
        scopes: Vec<Scope>,
    }

    struct Scope {
        dir: PathBuf,
        /// Identifiable relative scope path below the endpoint root.
        id: String,
        parent: Option<String>,
        children: usize,
        objective_passes: usize,
        objective_samples: u64,
        last_accepted: Option<StateRecord>,
        terminal: Option<TerminalPayload>,
        operations: Vec<LastOperation>,
        operation_sequence: u64,
    }

    /// Start state of an operation, retained while nested operations run.
    struct LastOperation {
        operation: &'static str,
        stage: Option<usize>,
        sweep: Option<usize>,
        started_sequence: u64,
        cert_warm_present: bool,
        cert_warm: Option<Vec<f64>>,
    }

    struct TerminalPayload {
        outcome: String,
        stop_reason: Option<String>,
        converged: Option<bool>,
        state: Option<TerminalState>,
    }

    #[derive(Serialize)]
    #[serde(untagged)]
    enum TerminalState {
        Params(Box<StateRecord>),
        Json(serde_json::Value),
    }

    impl Sink {
        fn fail(&mut self, error: impl Into<String>) {
            if self.error.is_none() {
                self.error = Some(error.into());
            }
        }

        fn stored_error(&self) -> Option<FitError> {
            self.error
                .as_ref()
                .map(|error| FitError::Endpoint(error.clone()))
        }
    }

    #[derive(Serialize)]
    struct ScopeRecord<'a> {
        schema: &'static str,
        kind: &'static str,
        scope: &'a str,
        parent: Option<&'a str>,
        depth: usize,
        source_digest: &'a str,
        ledger_path: &'a str,
        pid: u32,
    }

    #[derive(Clone, Serialize)]
    struct StateRecord {
        schema: &'static str,
        kind: &'static str,
        scope: String,
        source_digest: String,
        ledger_path: String,
        stage: usize,
        sweep: usize,
        layout: LayoutIdentity,
        theta_len: usize,
        theta_fnv1a64: String,
        theta: Vec<f64>,
        sigma_log: Vec<f64>,
        lambdas: StageLambdas,
        clip_k: f64,
        residual_start: usize,
        residual_free: Option<Vec<bool>>,
        trust_radius: Option<f64>,
        positive_trust_radius: Option<f64>,
        gradient_reference: Option<f64>,
        evaluations: usize,
        sample_evaluations: u64,
        work_scope: &'static str,
        operator_rows: usize,
        recent: Vec<f64>,
        certificate: Option<CertificateSummary>,
    }

    #[derive(Serialize)]
    struct TerminalRecord<'a> {
        schema: &'static str,
        kind: &'static str,
        scope: &'a str,
        source_digest: &'a str,
        ledger_path: &'a str,
        outcome: &'a str,
        stop_reason: Option<&'a str>,
        converged: Option<bool>,
        /// None if the fit did not reach a terminal state.
        state: Option<&'a TerminalState>,
        last_accepted: Option<&'a StateRecord>,
    }

    #[derive(Serialize)]
    struct ProposalRecord<'a> {
        schema: &'static str,
        kind: &'static str,
        scope: &'a str,
        stage: usize,
        sweep: usize,
        attempt: usize,
        candidate: &'static str,
        selected: bool,
        cost: f64,
        prediction: f64,
        metric_norm: f64,
        feasible: bool,
        passes_acceptance: bool,
        iterations: Option<usize>,
    }

    #[derive(Serialize)]
    struct ComponentRecord<'a, T: Serialize> {
        schema: &'static str,
        kind: &'static str,
        scope: &'a str,
        component: usize,
        state: &'a T,
    }

    /// The most recent named operation in this scope. `cert_warm_present`
    /// separates an absent warm vector from a captured `None`; `cert_warm` is
    /// `null` for the latter.
    #[derive(Serialize)]
    struct OperationRecord<'a> {
        schema: &'static str,
        kind: &'static str,
        scope: &'a str,
        source_digest: &'a str,
        ledger_path: &'a str,
        operation: &'static str,
        status: &'static str,
        stage: Option<usize>,
        sweep: Option<usize>,
        started_sequence: u64,
        completed_sequence: Option<u64>,
        cert_warm_present: bool,
        cert_warm: Option<&'a [f64]>,
        evaluations: usize,
        sample_evaluations: u64,
        objective_passes: usize,
        objective_samples: u64,
        certificate: Option<CertificateSummary>,
    }

    fn fnv_f64(values: &[f64]) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for value in values {
            for byte in value.to_bits().to_le_bytes() {
                hash ^= byte as u64;
                hash = hash.wrapping_mul(0x100000001b3);
            }
        }
        hash
    }

    fn write_json(path: &Path, value: &impl Serialize) -> core::result::Result<(), String> {
        let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
        let temporary = path.with_extension("tmp");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| error.to_string())?;
        file.write_all(&bytes).map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        fs::rename(&temporary, path).map_err(|error| error.to_string())?;
        Ok(())
    }

    fn append_json(path: &Path, value: &impl Serialize) -> core::result::Result<(), String> {
        let mut line = serde_json::to_vec(value).map_err(|error| error.to_string())?;
        line.push(b'\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| error.to_string())?;
        file.write_all(&line).map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        Ok(())
    }

    fn reserve_fit_dir(root: &Path) -> core::result::Result<(String, PathBuf), String> {
        let pid = std::process::id();
        loop {
            let sequence = FIT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let name = format!("fit-{pid}-{sequence}");
            let dir = root.join(&name);
            match fs::create_dir(&dir) {
                Ok(()) => return Ok((name, dir)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("reserve endpoint fit directory: {error}")),
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn state_record(
        kind: &'static str,
        scope: &str,
        source_digest: &str,
        ledger_path: &str,
        stage: usize,
        sweep: usize,
        params: &Params,
        lambdas: &StageLambdas,
        mask: Option<&ResidualMask>,
        trust_radius: Option<TrustRadius>,
        positive_trust_radius: Option<TrustRadius>,
        gradient_reference: Option<f64>,
        evaluations: usize,
        sample_evaluations: u64,
        operator_rows: usize,
        recent: &[f64],
        certificate: Option<&StationarityReport>,
    ) -> StateRecord {
        StateRecord {
            schema: SCHEMA,
            kind,
            scope: scope.to_string(),
            source_digest: source_digest.to_string(),
            ledger_path: ledger_path.to_string(),
            stage,
            sweep,
            layout: LayoutIdentity::of(&params.layout),
            theta_len: params.theta.len(),
            theta_fnv1a64: format!("{:016x}", fnv_f64(&params.theta)),
            theta: params.theta.clone(),
            sigma_log: params.theta[params.layout.sigma.clone()].to_vec(),
            lambdas: *lambdas,
            clip_k: params.clip_k(),
            residual_start: params.layout.residual.start,
            residual_free: mask.map(|mask| mask.free().to_vec()),
            trust_radius: trust_radius.map(TrustRadius::get),
            positive_trust_radius: positive_trust_radius.map(TrustRadius::get),
            gradient_reference,
            evaluations,
            sample_evaluations,
            work_scope: "invocation-objective-row-passes-including-descendants",
            operator_rows,
            recent: recent.to_vec(),
            certificate: certificate.map(certificate_summary),
        }
    }

    pub(crate) fn record_problem_pass(samples: usize) {
        SINK.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(sink) = borrow.as_mut() else {
                return;
            };
            for scope in &mut sink.scopes {
                scope.objective_passes = scope.objective_passes.saturating_add(1);
                scope.objective_samples = scope.objective_samples.saturating_add(samples as u64);
            }
        });
    }

    pub(crate) fn observed_work() -> (usize, u64) {
        SINK.with(|cell| {
            let borrow = cell.borrow();
            let Some(scope) = borrow.as_ref().and_then(|sink| sink.scopes.last()) else {
                return (0, 0);
            };
            (scope.objective_passes, scope.objective_samples)
        })
    }

    pub(crate) fn operation_started(
        operation: &'static str,
        stage: Option<usize>,
        sweep: Option<usize>,
        evaluations: usize,
        sample_evaluations: u64,
        cert_warm: Option<Option<&[f64]>>,
    ) -> Result<()> {
        SINK.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(sink) = borrow.as_mut() else {
                return Ok(());
            };
            let Some(scope) = sink.scopes.last() else {
                return Ok(());
            };
            let stage = stage.or_else(|| scope.operations.last().and_then(|last| last.stage));
            let sweep = sweep.or_else(|| scope.operations.last().and_then(|last| last.sweep));
            let started_sequence = scope
                .operation_sequence
                .checked_add(1)
                .ok_or_else(|| FitError::Endpoint("operation sequence overflow".to_owned()))?;
            let cert_warm_present = cert_warm.is_some();
            let cert_warm = cert_warm.flatten().map(|values| values.to_vec());
            let path = scope.dir.join("last_operation.json");
            let result = {
                let record = OperationRecord {
                    schema: SCHEMA,
                    kind: "last-operation",
                    scope: &scope.id,
                    source_digest: &sink.source_digest,
                    ledger_path: &sink.ledger_path,
                    operation,
                    status: "started",
                    stage,
                    sweep,
                    started_sequence,
                    completed_sequence: None,
                    cert_warm_present,
                    cert_warm: cert_warm.as_deref(),
                    evaluations,
                    sample_evaluations,
                    objective_passes: scope.objective_passes,
                    objective_samples: scope.objective_samples,
                    certificate: None,
                };
                write_json(&path, &record)
                    .and_then(|()| append_json(&scope.dir.join("operations.jsonl"), &record))
            };
            match result {
                Ok(()) => {
                    if let Some(scope) = sink.scopes.last_mut() {
                        scope.operation_sequence = started_sequence;
                        scope.operations.push(LastOperation {
                            operation,
                            stage,
                            sweep,
                            started_sequence,
                            cert_warm_present,
                            cert_warm,
                        });
                    }
                }
                Err(error) => sink.fail(error),
            }
            if let Some(error) = sink.stored_error() {
                return Err(error);
            }
            Ok(())
        })
    }

    /// Retains the start sequence and captured certificate warm state.
    pub(crate) fn operation_completed(
        operation: &'static str,
        evaluations: usize,
        sample_evaluations: u64,
        certificate: Option<&StationarityReport>,
    ) -> Result<()> {
        SINK.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(sink) = borrow.as_mut() else {
                return Ok(());
            };
            let Some(scope) = sink.scopes.last() else {
                return Ok(());
            };
            let completed_sequence = scope
                .operation_sequence
                .checked_add(1)
                .ok_or_else(|| FitError::Endpoint("operation sequence overflow".to_owned()))?;
            let (started_sequence, stage, sweep, cert_warm_present, cert_warm) =
                match scope.operations.last() {
                    Some(last) if last.operation == operation => (
                        last.started_sequence,
                        last.stage,
                        last.sweep,
                        last.cert_warm_present,
                        last.cert_warm.as_deref(),
                    ),
                    _ => {
                        return Err(FitError::Endpoint(format!(
                            "operation completion without matching start: {operation}"
                        )));
                    }
                };
            let path = scope.dir.join("last_operation.json");
            let result = {
                let record = OperationRecord {
                    schema: SCHEMA,
                    kind: "last-operation",
                    scope: &scope.id,
                    source_digest: &sink.source_digest,
                    ledger_path: &sink.ledger_path,
                    operation,
                    status: "completed",
                    stage,
                    sweep,
                    started_sequence,
                    completed_sequence: Some(completed_sequence),
                    cert_warm_present,
                    cert_warm,
                    evaluations,
                    sample_evaluations,
                    objective_passes: scope.objective_passes,
                    objective_samples: scope.objective_samples,
                    certificate: certificate.map(certificate_summary),
                };
                write_json(&path, &record)
                    .and_then(|()| append_json(&scope.dir.join("operations.jsonl"), &record))
            };
            match result {
                Ok(()) => {
                    if let Some(scope) = sink.scopes.last_mut() {
                        scope.operation_sequence = completed_sequence;
                        scope.operations.pop();
                    }
                }
                Err(error) => sink.fail(error),
            }
            if let Some(error) = sink.stored_error() {
                return Err(error);
            }
            Ok(())
        })
    }

    pub(crate) fn enabled() -> bool {
        SINK.with(|cell| cell.borrow().is_some())
    }

    pub(crate) fn open_from_env() -> Result<bool> {
        SINK.with(|cell| {
            let mut borrow = cell.borrow_mut();
            if borrow.is_some() {
                return open_child(&mut borrow);
            }
            let endpoint = std::env::var_os(ENDPOINT_ENV);
            let source = std::env::var_os(SOURCE_ENV);
            let ledger = std::env::var_os(LEDGER_ENV);
            let (endpoint, source, ledger) = match (endpoint, source, ledger) {
                (None, None, None) => return Ok(false),
                (Some(endpoint), Some(source), Some(ledger)) => (endpoint, source, ledger),
                _ => {
                    return Err(FitError::Endpoint(
                        "campaign endpoint env is partially configured".to_string(),
                    ));
                }
            };
            let root = PathBuf::from(endpoint);
            if !root.is_absolute() {
                return Err(FitError::Endpoint(
                    "campaign endpoint directory is not absolute".to_string(),
                ));
            }
            let source_digest = source
                .into_string()
                .map_err(|_| FitError::Endpoint("source digest is not UTF-8".to_string()))?;
            let ledger_path = ledger
                .into_string()
                .map_err(|_| FitError::Endpoint("ledger path is not UTF-8".to_string()))?;
            if source_digest.is_empty() || ledger_path.is_empty() {
                return Err(FitError::Endpoint(
                    "campaign endpoint source/ledger is empty".to_string(),
                ));
            }
            if !Path::new(&ledger_path).is_absolute() {
                return Err(FitError::Endpoint(
                    "campaign endpoint ledger path is not absolute".to_string(),
                ));
            }
            fs::create_dir_all(&root)
                .map_err(|error| FitError::Endpoint(format!("create endpoint root: {error}")))?;
            let (fit_id, dir) = reserve_fit_dir(&root).map_err(FitError::Endpoint)?;
            let scope = ScopeRecord {
                schema: SCHEMA,
                kind: "owner",
                scope: &fit_id,
                parent: None,
                depth: 0,
                source_digest: &source_digest,
                ledger_path: &ledger_path,
                pid: std::process::id(),
            };
            write_json(&dir.join("scope.json"), &scope).map_err(FitError::Endpoint)?;
            *borrow = Some(Sink {
                source_digest,
                ledger_path,
                error: None,
                scopes: vec![Scope {
                    dir,
                    id: fit_id,
                    parent: None,
                    children: 0,
                    objective_passes: 0,
                    objective_samples: 0,
                    last_accepted: None,
                    terminal: None,
                    operations: Vec::new(),
                    operation_sequence: 0,
                }],
            });
            Ok(true)
        })
    }

    /// False means `finish` closes only this child scope.
    fn open_child(borrow: &mut std::cell::RefMut<'_, Option<Sink>>) -> Result<bool> {
        let sink = borrow.as_mut().expect("sink is present");
        if let Some(error) = sink.stored_error() {
            return Err(error);
        }
        let Some(parent) = sink.scopes.last() else {
            return Err(FitError::Endpoint(
                "campaign endpoint scope stack is empty".to_string(),
            ));
        };
        let ordinal = parent.children + 1;
        let child_name = format!("child-{ordinal}");
        let child_id = format!("{}/children/{child_name}", parent.id);
        let parent_id = parent.id.clone();
        let dir = parent.dir.join("children").join(&child_name);
        let depth = sink.scopes.len();
        let result = {
            let record = ScopeRecord {
                schema: SCHEMA,
                kind: "child",
                scope: &child_id,
                parent: Some(&parent_id),
                depth,
                source_digest: &sink.source_digest,
                ledger_path: &sink.ledger_path,
                pid: std::process::id(),
            };
            fs::create_dir_all(&dir)
                .map_err(|error| format!("create endpoint child scope: {error}"))
                .and_then(|()| write_json(&dir.join("scope.json"), &record))
        };
        if let Err(error) = result {
            sink.fail(error);
            return Err(sink.stored_error().expect("stored error"));
        }
        if let Some(parent) = sink.scopes.last_mut() {
            parent.children = ordinal;
        }
        sink.scopes.push(Scope {
            dir,
            id: child_id,
            parent: Some(parent_id),
            children: 0,
            objective_passes: 0,
            objective_samples: 0,
            last_accepted: None,
            terminal: None,
            operations: Vec::new(),
            operation_sequence: 0,
        });
        Ok(false)
    }

    pub(crate) fn finish(owner: bool, ok: bool, outcome: &str) -> Result<()> {
        SINK.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(sink) = borrow.as_mut() else {
                return Ok(());
            };
            if !owner {
                let Some(scope) = sink.scopes.pop() else {
                    return Ok(());
                };
                if scope.parent.is_none() {
                    sink.scopes.push(scope);
                    return Err(FitError::Endpoint(
                        "campaign endpoint owner scope closed as a child".to_string(),
                    ));
                }
                let complete = ok && sink.error.is_none();
                write_terminal(sink, &scope, complete, outcome);
                if let Some(error) = sink.stored_error() {
                    return Err(error);
                }
                return Ok(());
            }
            while sink.scopes.len() > 1 {
                let scope = sink.scopes.pop().expect("nested endpoint scope");
                write_terminal(sink, &scope, false, "scope-abandoned");
            }
            let Some(scope) = sink.scopes.pop() else {
                return Ok(());
            };
            if scope.parent.is_some() {
                sink.scopes.push(scope);
                return Err(FitError::Endpoint(
                    "campaign endpoint owner scope is missing".to_string(),
                ));
            }
            let complete = ok && sink.error.is_none();
            write_terminal(sink, &scope, complete, outcome);
            let error = sink.error.take();
            *borrow = None;
            match error {
                Some(error) => Err(FitError::Endpoint(error)),
                None => Ok(()),
            }
        })
    }

    fn write_terminal(sink: &mut Sink, scope: &Scope, ok: bool, outcome: &str) {
        let payload = if ok { scope.terminal.as_ref() } else { None };
        let terminal = TerminalRecord {
            schema: SCHEMA,
            kind: if ok && payload.is_some() {
                "terminal"
            } else if ok {
                "terminal-unrecorded"
            } else {
                "terminal-error"
            },
            scope: &scope.id,
            source_digest: &sink.source_digest,
            ledger_path: &sink.ledger_path,
            outcome: payload.map_or(outcome, |payload| payload.outcome.as_str()),
            stop_reason: payload.and_then(|payload| payload.stop_reason.as_deref()),
            converged: payload.and_then(|payload| payload.converged),
            state: payload.and_then(|payload| payload.state.as_ref()),
            last_accepted: scope.last_accepted.as_ref(),
        };
        if let Err(error) = write_json(&scope.dir.join("terminal.json"), &terminal) {
            sink.fail(error);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::fit) fn record_accepted(
        stage: usize,
        sweep: usize,
        params: &Params,
        lambdas: &StageLambdas,
        mask: &ResidualMask,
        trust_radius: Option<TrustRadius>,
        positive_trust_radius: Option<TrustRadius>,
        gradient_reference: Option<f64>,
        operator_rows: usize,
        recent: &[f64],
        certificate: Option<&StationarityReport>,
    ) -> Result<()> {
        SINK.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(sink) = borrow.as_mut() else {
                return Ok(());
            };
            let Some(scope) = sink.scopes.last() else {
                return Ok(());
            };
            let state = state_record(
                "last-accepted",
                &scope.id,
                &sink.source_digest,
                &sink.ledger_path,
                stage,
                sweep,
                params,
                lambdas,
                Some(mask),
                trust_radius,
                positive_trust_radius,
                gradient_reference,
                scope.objective_passes,
                scope.objective_samples,
                operator_rows,
                recent,
                certificate,
            );
            let dir = scope.dir.clone();
            match write_json(&dir.join("last_accepted.json"), &state) {
                Ok(()) => {
                    if let Some(scope) = sink.scopes.last_mut() {
                        scope.last_accepted = Some(state);
                    }
                }
                Err(error) => sink.fail(error),
            }
            if let Some(error) = sink.stored_error() {
                return Err(error);
            }
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::fit) fn record_terminal_params(
        outcome: &str,
        stop_reason: &'static str,
        converged: bool,
        stage: usize,
        sweep: usize,
        params: &Params,
        lambdas: &StageLambdas,
        mask: Option<&ResidualMask>,
        trust_radius: Option<TrustRadius>,
        positive_trust_radius: Option<TrustRadius>,
        gradient_reference: Option<f64>,
        operator_rows: usize,
        recent: &[f64],
        certificate: Option<&StationarityReport>,
    ) -> Result<()> {
        SINK.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(sink) = borrow.as_mut() else {
                return Ok(());
            };
            let Some(scope) = sink.scopes.last() else {
                return Ok(());
            };
            let state = state_record(
                "terminal-state",
                &scope.id,
                &sink.source_digest,
                &sink.ledger_path,
                stage,
                sweep,
                params,
                lambdas,
                mask,
                trust_radius,
                positive_trust_radius,
                gradient_reference,
                scope.objective_passes,
                scope.objective_samples,
                operator_rows,
                recent,
                certificate,
            );
            if let Some(scope) = sink.scopes.last_mut() {
                scope.terminal = Some(TerminalPayload {
                    outcome: outcome.to_string(),
                    stop_reason: Some(stop_reason.to_string()),
                    converged: Some(converged),
                    state: Some(TerminalState::Params(Box::new(state))),
                });
            }
            if let Some(error) = sink.stored_error() {
                return Err(error);
            }
            Ok(())
        })
    }

    pub(crate) fn record_terminal_json<T: Serialize>(
        outcome: &str,
        stop_reason: Option<&'static str>,
        converged: Option<bool>,
        state: &T,
    ) -> Result<()> {
        if !enabled() {
            return Ok(());
        }
        let value = serde_json::to_value(state)
            .map_err(|error| FitError::Endpoint(format!("serialize terminal state: {error}")))?;
        SINK.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(sink) = borrow.as_mut() else {
                return Ok(());
            };
            if let Some(scope) = sink.scopes.last_mut() {
                scope.terminal = Some(TerminalPayload {
                    outcome: outcome.to_string(),
                    stop_reason: stop_reason.map(|reason| reason.to_string()),
                    converged,
                    state: Some(TerminalState::Json(value)),
                });
            }
            if let Some(error) = sink.stored_error() {
                return Err(error);
            }
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_proposal(
        stage: usize,
        sweep: usize,
        attempt: usize,
        candidate: &'static str,
        selected: bool,
        cost: f64,
        prediction: f64,
        metric_norm: f64,
        feasible: bool,
        passes_acceptance: bool,
        iterations: Option<usize>,
    ) -> Result<()> {
        SINK.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(sink) = borrow.as_mut() else {
                return Ok(());
            };
            let Some(scope) = sink.scopes.last() else {
                return Ok(());
            };
            let path = scope.dir.join("proposals.jsonl");
            let result = {
                let record = ProposalRecord {
                    schema: SCHEMA,
                    kind: "proposal",
                    scope: &scope.id,
                    stage,
                    sweep,
                    attempt,
                    candidate,
                    selected,
                    cost,
                    prediction,
                    metric_norm,
                    feasible,
                    passes_acceptance,
                    iterations,
                };
                append_json(&path, &record)
            };
            if let Err(error) = result {
                sink.fail(error);
            }
            if let Some(error) = sink.stored_error() {
                return Err(error);
            }
            Ok(())
        })
    }

    pub(crate) fn record_component<T: Serialize>(component: usize, state: &T) -> Result<()> {
        SINK.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(sink) = borrow.as_mut() else {
                return Ok(());
            };
            let Some(scope) = sink.scopes.last() else {
                return Ok(());
            };
            let dir = scope
                .dir
                .join("components")
                .join(format!("component-{component}"));
            let result = {
                let record = ComponentRecord {
                    schema: SCHEMA,
                    kind: "component-last-accepted",
                    scope: &scope.id,
                    component,
                    state,
                };
                fs::create_dir_all(&dir)
                    .map_err(|error| format!("create endpoint component scope: {error}"))
                    .and_then(|()| write_json(&dir.join("last_accepted.json"), &record))
            };
            if let Err(error) = result {
                sink.fail(error);
            }
            if let Some(error) = sink.stored_error() {
                return Err(error);
            }
            Ok(())
        })
    }
}

#[cfg(not(all(feature = "synth", not(target_arch = "wasm32"))))]
mod native {
    use crate::TrustRadius;
    use crate::layout::Params;
    use crate::types::{Result, StageLambdas, StationarityReport};

    use super::super::ResidualMask;

    #[inline(always)]
    pub(crate) fn record_problem_pass(_samples: usize) {}

    #[inline(always)]
    pub(crate) fn observed_work() -> (usize, u64) {
        (0, 0)
    }

    pub(crate) fn operation_started(
        _operation: &'static str,
        _stage: Option<usize>,
        _sweep: Option<usize>,
        _evaluations: usize,
        _sample_evaluations: u64,
        _cert_warm: Option<Option<&[f64]>>,
    ) -> Result<()> {
        Ok(())
    }

    pub(crate) fn operation_completed(
        _operation: &'static str,
        _evaluations: usize,
        _sample_evaluations: u64,
        _certificate: Option<&StationarityReport>,
    ) -> Result<()> {
        Ok(())
    }

    pub(crate) fn enabled() -> bool {
        false
    }

    pub(crate) fn open_from_env() -> Result<bool> {
        Ok(false)
    }

    pub(crate) fn finish(_owner: bool, _ok: bool, _outcome: &str) -> Result<()> {
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::fit) fn record_accepted(
        _stage: usize,
        _sweep: usize,
        _params: &Params,
        _lambdas: &StageLambdas,
        _mask: &ResidualMask,
        _trust_radius: Option<TrustRadius>,
        _positive_trust_radius: Option<TrustRadius>,
        _gradient_reference: Option<f64>,
        _operator_rows: usize,
        _recent: &[f64],
        _certificate: Option<&StationarityReport>,
    ) -> Result<()> {
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::fit) fn record_terminal_params(
        _outcome: &str,
        _stop_reason: &'static str,
        _converged: bool,
        _stage: usize,
        _sweep: usize,
        _params: &Params,
        _lambdas: &StageLambdas,
        _mask: Option<&ResidualMask>,
        _trust_radius: Option<TrustRadius>,
        _positive_trust_radius: Option<TrustRadius>,
        _gradient_reference: Option<f64>,
        _operator_rows: usize,
        _recent: &[f64],
        _certificate: Option<&StationarityReport>,
    ) -> Result<()> {
        Ok(())
    }

    pub(crate) fn record_terminal_json<T: serde::Serialize>(
        _outcome: &str,
        _stop_reason: Option<&'static str>,
        _converged: Option<bool>,
        _state: &T,
    ) -> Result<()> {
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_proposal(
        _stage: usize,
        _sweep: usize,
        _attempt: usize,
        _candidate: &'static str,
        _selected: bool,
        _cost: f64,
        _prediction: f64,
        _metric_norm: f64,
        _feasible: bool,
        _passes_acceptance: bool,
        _iterations: Option<usize>,
    ) -> Result<()> {
        Ok(())
    }

    pub(crate) fn record_component<T: serde::Serialize>(
        _component: usize,
        _state: &T,
    ) -> Result<()> {
        Ok(())
    }
}

pub(in crate::fit) use native::record_accepted;
pub(in crate::fit) use native::record_terminal_params;
pub(crate) use native::{
    enabled, finish, observed_work, open_from_env, operation_completed, operation_started,
    record_component, record_problem_pass, record_proposal, record_terminal_json,
};
