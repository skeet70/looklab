// SPDX-License-Identifier: AGPL-3.0-or-later
//! Native developer snapshots. Read only captures from a trusted run of the same source tree.

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    FitThreads, HierInput, HierOptions, NativeEndpoint, PostJoint, finish_hierarchical,
    fit_hierarchical_impl, fit_realizations_impl,
};
use crate::types::{FitError, Result};

#[cfg(all(test, feature = "synth"))]
mod tests;

const MAGIC: &[u8; 8] = b"LLFIT\0\0\x01";
const CAPTURE_DIR: &str = "LOOKLAB_FIT_CAPTURE_DIR";
static NEXT_CALL: AtomicU64 = AtomicU64::new(1);

#[derive(Serialize, Deserialize)]
enum Snapshot<I, O, E, S> {
    Hierarchical {
        input: I,
        options: O,
        endpoint: Option<E>,
    },
    Realizations {
        input: I,
        options: O,
    },
    PostJoint {
        input: I,
        options: O,
        state: S,
    },
}

type BorrowedSnapshot<'a> =
    Snapshot<&'a HierInput, &'a HierOptions, &'a NativeEndpoint, &'a PostJoint>;
type OwnedSnapshot = Snapshot<HierInput, HierOptions, NativeEndpoint, Box<PostJoint>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayPhase {
    Hierarchical,
    Realizations,
    PostJoint,
}

impl ReplayPhase {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Hierarchical => "hierarchical",
            Self::Realizations => "realizations",
            Self::PostJoint => "post-joint",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputDigest([u8; 32]);

impl std::fmt::Display for OutputDigest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct ReplayReport {
    pub phase: ReplayPhase,
    pub wall_time: Duration,
    pub load_time: Duration,
    pub phase_time: Duration,
    pub digest: OutputDigest,
}

pub(super) struct CallCapture {
    base: PathBuf,
}

impl CallCapture {
    pub(super) fn hierarchical(
        input: &HierInput,
        options: &HierOptions,
        endpoint: Option<&NativeEndpoint>,
    ) -> Result<Option<Self>> {
        Self::from_env(
            ReplayPhase::Hierarchical,
            &Snapshot::Hierarchical {
                input,
                options,
                endpoint,
            },
        )
    }

    pub(super) fn realizations(input: &HierInput, options: &HierOptions) -> Result<Option<Self>> {
        Self::from_env(
            ReplayPhase::Realizations,
            &Snapshot::Realizations { input, options },
        )
    }

    fn from_env(phase: ReplayPhase, snapshot: &BorrowedSnapshot<'_>) -> Result<Option<Self>> {
        std::env::var_os(CAPTURE_DIR)
            .map(|dir| Self::start(Path::new(&dir), phase, snapshot))
            .transpose()
    }

    fn start(dir: &Path, phase: ReplayPhase, snapshot: &BorrowedSnapshot<'_>) -> Result<Self> {
        let number = NEXT_CALL.fetch_add(1, Ordering::Relaxed);
        let base = dir.join(format!("{}-{number:06}", std::process::id()));
        let capture = Self { base };
        capture.write_snapshot(phase, snapshot)?;
        Ok(capture)
    }

    fn snapshot_path(&self, phase: ReplayPhase) -> PathBuf {
        self.base.with_extension(format!("{}.cbor", phase.label()))
    }

    fn write_snapshot(&self, phase: ReplayPhase, snapshot: &BorrowedSnapshot<'_>) -> Result<()> {
        let path = self.snapshot_path(phase);
        write_atomic(&path, |out| encode(snapshot, out))?;
        tracing::info!(phase = phase.label(), path = %path.display(), "fit replay snapshot captured");
        Ok(())
    }

    pub(super) fn post_joint(
        &self,
        input: &HierInput,
        options: &HierOptions,
        state: &PostJoint,
    ) -> Result<()> {
        self.write_snapshot(
            ReplayPhase::PostJoint,
            &Snapshot::PostJoint {
                input,
                options,
                state,
            },
        )
    }

    pub(super) fn finish(&self, output: &impl Serialize) -> Result<()> {
        let digest = digest(output)?;
        write_atomic(&self.base.with_extension("sha256"), |out| {
            writeln!(out, "{digest}").map_err(|err| err.to_string())
        })
    }
}

fn write_atomic(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<&mut File>) -> Result<(), String>,
) -> Result<()> {
    let result = || -> Result<(), String> {
        let dir = path.parent().expect("capture path has a parent");
        let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|err| err.to_string())?;
        let mut writer = BufWriter::new(file.as_file_mut());
        write(&mut writer)?;
        writer.flush().map_err(|err| err.to_string())?;
        drop(writer);
        file.persist_noclobber(path)
            .map_err(|err| err.to_string())?;
        Ok(())
    };
    result().map_err(|err| FitError::Replay(format!("{}: {err}", path.display())))
}

fn encode(snapshot: &impl Serialize, mut out: impl Write) -> Result<(), String> {
    out.write_all(MAGIC).map_err(|err| err.to_string())?;
    ciborium::into_writer(snapshot, out).map_err(|err| err.to_string())
}

fn decode(mut input: impl BufRead) -> Result<OwnedSnapshot, String> {
    let mut magic = [0; MAGIC.len()];
    input
        .read_exact(&mut magic)
        .map_err(|err| err.to_string())?;
    if &magic != MAGIC {
        return Err("unsupported snapshot format".to_string());
    }
    let snapshot = ciborium::from_reader(&mut input).map_err(|err| err.to_string())?;
    if !input.fill_buf().map_err(|err| err.to_string())?.is_empty() {
        return Err("trailing data in snapshot".to_string());
    }
    Ok(snapshot)
}

#[expect(clippy::disallowed_methods, reason = "native replay file input")]
fn read_snapshot(path: &Path) -> Result<OwnedSnapshot> {
    File::open(path)
        .map_err(|err| err.to_string())
        .and_then(|file| decode(BufReader::new(file)))
        .map_err(|err| FitError::Replay(format!("{}: {err}", path.display())))
}

#[derive(Default)]
struct DigestWriter(Sha256);

impl Write for DigestWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn digest(output: &impl Serialize) -> Result<OutputDigest> {
    let mut writer = BufWriter::new(DigestWriter::default());
    ciborium::into_writer(output, &mut writer).map_err(|err| FitError::Replay(err.to_string()))?;
    let hash = writer
        .into_inner()
        .map_err(|err| FitError::Replay(err.to_string()))?
        .0;
    Ok(OutputDigest(hash.finalize().into()))
}

/// The digest covers the lossless CBOR encoding of the complete fit result.
#[expect(clippy::disallowed_types, reason = "native replay timing")]
pub fn replay(path: &Path, threads: FitThreads) -> Result<ReplayReport> {
    let wall_start = Instant::now();
    let snapshot = read_snapshot(path)?;
    let load_time = wall_start.elapsed();
    let start = Instant::now();
    let (phase, phase_time, digest) = match snapshot {
        Snapshot::Hierarchical {
            input,
            mut options,
            endpoint,
        } => {
            options.threads = threads;
            let fit = fit_hierarchical_impl(&input, &options, endpoint.as_ref(), None)?;
            (ReplayPhase::Hierarchical, start.elapsed(), digest(&fit)?)
        }
        Snapshot::Realizations { input, mut options } => {
            options.threads = threads;
            let fit = fit_realizations_impl(&input, &options)?;
            (ReplayPhase::Realizations, start.elapsed(), digest(&fit)?)
        }
        Snapshot::PostJoint {
            input,
            mut options,
            state,
        } => {
            options.threads = threads;
            let fit = finish_hierarchical(&input, &options, *state)?;
            (ReplayPhase::PostJoint, start.elapsed(), digest(&fit)?)
        }
    };
    Ok(ReplayReport {
        phase,
        wall_time: wall_start.elapsed(),
        load_time,
        phase_time,
        digest,
    })
}
