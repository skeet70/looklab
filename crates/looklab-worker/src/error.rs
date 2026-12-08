// SPDX-License-Identifier: AGPL-3.0-or-later

/// Jobs retry a variant unless [`WorkerError::permanent`] holds.
#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    #[error("model store: {0}")]
    ModelStore(#[from] looklab_server::model_store::StoreError),
    #[error("database: {0}")]
    Open(#[from] looklab_server::DbError),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("yaml: {0}")]
    Yaml(#[from] serde_norway::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("task: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("fit: {0}")]
    Fit(#[from] looklab_fit::FitError),
    #[error("body: {0}")]
    Body(#[from] looklab_body::BodyError),
    #[error("samples: {0}")]
    Samples(#[from] looklab_samples::Error),
    #[error("model: {0}")]
    Model(#[from] looklab_model::ModelError),
    #[error("realization: {0}")]
    Realization(#[from] looklab_model::realization::RealizationError),
    #[error("trust: {0}")]
    Trust(#[from] looklab_trust::TrustError),
    #[error("publish: {0}")]
    Publish(#[from] looklab_publish::PublishError),
    #[error("card: {0}")]
    Card(#[from] looklab_export::card::CardError),
    #[error("lut: {0}")]
    Lut(#[from] looklab_export::LutLookError),
    #[error("manifest: {0}")]
    Admin(#[from] looklab_server::admin::AdminError),
    #[error("data: {0}")]
    Data(String),
    #[error("{}: a body input transform is required", path.display())]
    TransformUnavailable { path: std::path::PathBuf },
    #[error(
        "release {version} predates the relative exposure gauge; a moderator-approved audited re-anchor and refit is required"
    )]
    MigrationRequired { version: u32 },
    #[error("{look} {version} has no recoverable release provenance")]
    MissingProvenance { look: String, version: u32 },
    #[error("job: {0}")]
    Job(String),
}

impl WorkerError {
    /// True when retrying cannot change the outcome.
    pub fn permanent(&self) -> bool {
        match self {
            Self::Data(_)
            | Self::Job(_)
            | Self::MigrationRequired { .. }
            | Self::MissingProvenance { .. }
            | Self::Lut(_)
            | Self::TransformUnavailable { .. } => true,
            Self::Fit(error) => terminal_fit_error(error),
            Self::Admin(error) => !matches!(error, looklab_server::admin::AdminError::Database(_)),
            Self::ModelStore(error) => matches!(
                error,
                looklab_server::model_store::StoreError::InvalidInput(_)
                    | looklab_server::model_store::StoreError::Value(_)
                    | looklab_server::model_store::StoreError::Report(_)
                    | looklab_server::model_store::StoreError::UnknownFamilyTarget(_)
                    | looklab_server::model_store::StoreError::SchemaBodyMismatch { .. }
                    | looklab_server::model_store::StoreError::UnknownEpoch { .. }
                    | looklab_server::model_store::StoreError::UnknownNativeSim { .. }
            ),
            _ => false,
        }
    }
}

pub(crate) fn terminal_fit_error(error: &looklab_fit::FitError) -> bool {
    use looklab_fit::FitError;
    use looklab_model::{ModelError, realization::RealizationError};

    match error {
        FitError::Model(error) | FitError::Realization(RealizationError::Model(error)) => {
            matches!(
                error,
                ModelError::NegativeToneBeta
                    | ModelError::Knots
                    | ModelError::CoefficientLength { .. }
                    | ModelError::MissingCoefficient(_)
                    | ModelError::UnknownCoefficient(_)
                    | ModelError::Format(_)
                    | ModelError::Invalid(_)
                    | ModelError::ViewingConditions
            )
        }
        FitError::NoImages
        | FitError::EmptyImage { .. }
        | FitError::NoSamples
        | FitError::NoModelErrorEvidence
        | FitError::ModelErrorFailed
        | FitError::HeldOutRefitNotConverged
        | FitError::NonFiniteProbeEstimate { .. }
        | FitError::SampleTrustLength { .. }
        | FitError::UnknownExposureMode { .. }
        | FitError::Samples(_)
        | FitError::SingularRegularization
        | FitError::UncertaintyFactorization
        | FitError::UncertaintySolve
        | FitError::Schema(_)
        | FitError::NoNativeImages
        | FitError::Realization(
            RealizationError::ColorimetricToneDelta | RealizationError::Invalid(_),
        )
        | FitError::Hierarchy(_)
        | FitError::MultiBodyPinnedExposure { .. }
        | FitError::BodyInverseDomain
        | FitError::EntryOutOfDomain
        | FitError::WarmStartOutOfDomain(_)
        | FitError::ResumeMismatch
        | FitError::NativeStageMismatch
        | FitError::NativeStageMemo(_)
        | FitError::NativeStageMemoWrite(_)
        | FitError::RowContext(_)
        | FitError::Firmware(_)
        | FitError::MissingGauge(_)
        | FitError::CalibrationPin { .. }
        | FitError::CalibrationNoise(_) => true,
        _ => false,
    }
}

pub type Result<T, E = WorkerError> = core::result::Result<T, E>;
