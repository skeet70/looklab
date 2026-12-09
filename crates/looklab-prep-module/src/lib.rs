// SPDX-License-Identifier: AGPL-3.0-or-later
//! Reproducible preparation module: plain C ABI, no imports, no randomness.
//! [`abi::ll_call`] takes `postcard(Result<Response, ModuleError>)`.

pub mod abi;
mod error;
mod ops;
mod types;

pub use error::ModuleError;
pub use looklab_prep::PREP_VERSION;
pub use types::{
    AlignmentSummary, BeginPrepareRequest, BlobSummary, BuildManifestRequest,
    BuildManifestResponse, BuildSendManifestRequest, BuildSendManifestResponse,
    EncodeEnvelopeRequest, EncodeEnvelopeResponse, FinishPrepareRequest, ManifestImageInput,
    ObserveJpegRequest, ParseEnvelopeRequest, ParseEnvelopeResponse, PowParamsSpec, PrepareRequest,
    PrepareResponse, PreparedImageView, PriorTransformSpec, Response, SampleJpegRequest,
    SolvePowRequest, SolvePowResponse, VersionRequest, VersionResponse,
};

use looklab_prep::{StreamingGroup, StreamingSelection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Version of the postcard request and response contract behind `ll_call`.
pub const MODULE_ABI_VERSION: u32 = 6;

const BUILD_ID_TABLE: &[u8] = concat!(
    "looklab-prep-module/",
    env!("CARGO_PKG_VERSION"),
    "\0ll_alloc\0ll_free\0ll_call\0",
    "version\0prepare\0build_manifest\0build_send_manifest\0encode_envelope\0solve_pow\0parse_envelope\0",
    "begin_prepare\0observe_jpeg\0finish_prepare\0sample_jpeg\0",
)
.as_bytes();

pub fn build_id() -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(BUILD_ID_TABLE);
    for (label, version) in [
        ("abi", MODULE_ABI_VERSION),
        ("prep", PREP_VERSION),
        ("envelope", u32::from(looklab_upload::VERSION)),
        ("envelope_pending", u32::from(looklab_upload::VERSION_V6)),
        (
            "send_manifest",
            u32::from(looklab_upload::SEND_MANIFEST_VERSION),
        ),
    ] {
        hasher.update(label.as_bytes());
        hasher.update(b"\0");
        hasher.update(version.to_le_bytes());
    }
    hasher.finalize().into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u32)]
pub enum Function {
    Version = 1,
    Prepare = 2,
    BuildManifest = 3,
    EncodeEnvelope = 4,
    SolvePow = 5,
    ParseEnvelope = 6,
    BuildSendManifest = 7,
    BeginPrepare = 8,
    ObserveJpeg = 9,
    FinishPrepare = 10,
    SampleJpeg = 11,
}

impl Function {
    pub const fn id(self) -> u32 {
        self as u32
    }

    pub const fn from_id(fn_id: u32) -> Option<Self> {
        Some(match fn_id {
            1 => Self::Version,
            2 => Self::Prepare,
            3 => Self::BuildManifest,
            4 => Self::EncodeEnvelope,
            5 => Self::SolvePow,
            6 => Self::ParseEnvelope,
            7 => Self::BuildSendManifest,
            8 => Self::BeginPrepare,
            9 => Self::ObserveJpeg,
            10 => Self::FinishPrepare,
            11 => Self::SampleJpeg,
            _ => return None,
        })
    }
}

pub fn version() -> VersionResponse {
    VersionResponse {
        module_abi_version: MODULE_ABI_VERSION,
        prep_version: PREP_VERSION,
        crate_version: env!("CARGO_PKG_VERSION").to_owned(),
        build_id: build_id(),
    }
}

/// Runs one function on a postcard request and returns the postcard result.
pub fn dispatch(fn_id: u32, input: &[u8]) -> Vec<u8> {
    encode_result(dispatch_one_shot(fn_id, input))
}

fn dispatch_one_shot(fn_id: u32, input: &[u8]) -> Result<Response, ModuleError> {
    match Function::from_id(fn_id) {
        None => Err(ModuleError::UnknownFunction { fn_id }),
        Some(Function::Version) => request::<VersionRequest>(Function::Version, input)
            .map(|_| Response::Version(version())),
        Some(Function::Prepare) => request::<ops::PrepareInput<'_>>(Function::Prepare, input)
            .and_then(|request| ops::prepare(request).map(Response::Prepare)),
        Some(Function::BuildManifest) => {
            request::<BuildManifestRequest>(Function::BuildManifest, input)
                .and_then(|request| ops::build_manifest(request).map(Response::BuildManifest))
        }
        Some(Function::BuildSendManifest) => {
            request::<BuildSendManifestRequest>(Function::BuildSendManifest, input).and_then(
                |request| ops::build_send_manifest(request).map(Response::BuildSendManifest),
            )
        }
        Some(Function::EncodeEnvelope) => {
            request::<EncodeEnvelopeRequest>(Function::EncodeEnvelope, input)
                .and_then(|request| ops::encode_envelope(request).map(Response::EncodeEnvelope))
        }
        Some(Function::SolvePow) => request::<SolvePowRequest>(Function::SolvePow, input)
            .and_then(|request| ops::solve_pow(request).map(Response::SolvePow)),
        Some(Function::ParseEnvelope) => {
            request::<ParseEnvelopeRequest>(Function::ParseEnvelope, input).and_then(|request| {
                ops::parse_envelope(request)
                    .map(|response| Response::ParseEnvelope(Box::new(response)))
            })
        }
        Some(
            Function::BeginPrepare
            | Function::ObserveJpeg
            | Function::FinishPrepare
            | Function::SampleJpeg,
        ) => Err(state_error(
            "streaming preparation requires a stateful dispatcher",
        )),
    }
}

fn encode_result(result: Result<Response, ModuleError>) -> Vec<u8> {
    // A postcard encoding of these fixed structs has no failure mode.
    postcard::to_allocvec(&result).expect("module responses always encode")
}

// There is at most one state per dispatcher; keeping it inline avoids allocation.
#[allow(clippy::large_enum_variant)]
enum PrepareState {
    Observing {
        group: StreamingGroup,
        members: u32,
        observed: u32,
        accepted: u32,
    },
    Sampling {
        selection: StreamingSelection,
        members: u32,
        next: u32,
    },
}

/// Per-worker preparation state. Fatal calls abandon the active group.
#[derive(Default)]
pub struct StatefulDispatcher {
    active: Option<PrepareState>,
}

impl StatefulDispatcher {
    pub fn dispatch(&mut self, fn_id: u32, input: &[u8]) -> Vec<u8> {
        encode_result(self.call(fn_id, input))
    }

    fn call(&mut self, fn_id: u32, input: &[u8]) -> Result<Response, ModuleError> {
        // Take ownership before decoding; malformed requests, errors and interrupted
        // sequences cannot leave a partially advanced group in the dispatcher.
        let active = self.active.take();
        match Function::from_id(fn_id) {
            Some(Function::BeginPrepare) => {
                drop(active);
                let request = request::<ops::BeginPrepareInput<'_>>(Function::BeginPrepare, input)?;
                let members = request.members;
                let group = match ops::begin_prepare(request)? {
                    Ok(group) => group,
                    Err(message) => return Ok(Response::AlignmentRejected { message }),
                };
                self.active = Some(PrepareState::Observing {
                    group,
                    members,
                    observed: 1,
                    accepted: 1,
                });
                Ok(Response::PrepareStage)
            }
            Some(Function::ObserveJpeg) => {
                let Some(PrepareState::Observing {
                    mut group,
                    members,
                    observed,
                    accepted,
                }) = active
                else {
                    return Err(state_error("no group awaiting JPEG observation"));
                };
                if observed >= members {
                    return Err(state_error("all group JPEGs have already been observed"));
                }
                let request = request::<ops::ObserveJpegInput<'_>>(Function::ObserveJpeg, input)?;
                let rejection = group.observe(request.jpeg).map_err(ModuleError::prep)?;
                let accepted = accepted + u32::from(rejection.is_none());
                self.active = Some(PrepareState::Observing {
                    group,
                    members,
                    observed: observed + 1,
                    accepted,
                });
                Ok(match rejection {
                    Some(error) => Response::AlignmentRejected {
                        message: error.to_string(),
                    },
                    None => Response::PrepareStage,
                })
            }
            Some(Function::FinishPrepare) => {
                let Some(PrepareState::Observing {
                    group,
                    members,
                    observed,
                    accepted,
                }) = active
                else {
                    return Err(state_error("no group awaiting selection"));
                };
                if observed != members {
                    return Err(state_error("not all group JPEGs have been observed"));
                }
                request::<FinishPrepareRequest>(Function::FinishPrepare, input)?;
                let selection = group.finish().map_err(ModuleError::prep)?;
                self.active = Some(PrepareState::Sampling {
                    selection,
                    members: accepted,
                    next: 0,
                });
                Ok(Response::PrepareStage)
            }
            Some(Function::SampleJpeg) => {
                let Some(PrepareState::Sampling {
                    selection,
                    members,
                    next,
                }) = active
                else {
                    return Err(state_error("no group awaiting JPEG sampling"));
                };
                let request = request::<ops::SampleJpegInput<'_>>(Function::SampleJpeg, input)?;
                if request.index != next {
                    return Err(state_error("group JPEGs must be sampled in order"));
                }
                let image = selection
                    .sample(next as usize, request.jpeg)
                    .map_err(ModuleError::prep)?;
                let view = ops::prepared_view(image)?;
                if next + 1 < members {
                    self.active = Some(PrepareState::Sampling {
                        selection,
                        members,
                        next: next + 1,
                    });
                }
                Ok(Response::SampleJpeg(view))
            }
            _ => {
                drop(active);
                dispatch_one_shot(fn_id, input)
            }
        }
    }
}

fn state_error(message: &str) -> ModuleError {
    ModuleError::PrepareState {
        message: message.to_owned(),
    }
}

fn request<'a, T: Deserialize<'a>>(function: Function, input: &'a [u8]) -> Result<T, ModuleError> {
    let (request, rest) =
        postcard::take_from_bytes(input).map_err(|error| ModuleError::Request {
            function,
            message: error.to_string(),
        })?;
    if !rest.is_empty() {
        return Err(ModuleError::Request {
            function,
            message: format!("{} trailing bytes", rest.len()),
        });
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_function_is_an_error_response() {
        let output = dispatch(99, &[]);
        let response: Result<Response, ModuleError> =
            postcard::from_bytes(&output).expect("error response decodes");
        assert!(matches!(
            response,
            Err(ModuleError::UnknownFunction { fn_id: 99 })
        ));
    }
}
