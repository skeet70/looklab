// SPDX-License-Identifier: AGPL-3.0-or-later
//! Concurrent execution inside the hierarchical fit (docs/02 §4.3): the independent per-family
//! solves of one stage, and the ordered row visits of the component joint refinement. Outputs are
//! combined in the serial order. Only native builds with the `parallel` feature use threads.

use core::num::NonZeroUsize;
use core::ops::Range;

use crate::types::Result;

/// Upper bound on threads used by one hierarchical fit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub struct FitThreads(NonZeroUsize);

impl FitThreads {
    pub const SERIAL: Self = Self(NonZeroUsize::MIN);

    pub const fn new(threads: NonZeroUsize) -> Self {
        Self(threads)
    }

    /// The host's available parallelism; [`Self::SERIAL`] without the `parallel` feature and on
    /// wasm32.
    pub fn available() -> Self {
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        {
            std::thread::available_parallelism().map_or(Self::SERIAL, Self)
        }
        #[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
        {
            Self::SERIAL
        }
    }

    pub const fn get(self) -> NonZeroUsize {
        self.0
    }
}

impl Default for FitThreads {
    fn default() -> Self {
        Self::available()
    }
}

/// Largest single charge any solve deducts from the work budget.
const MAX_CHARGE: f64 = 18_446_744_073_709_551_616.0;

/// Whether every charge leaves `remaining` unchanged, so each solve of a stage starts from the
/// same budget no matter which solves ran before it.
fn unbounded(remaining: f64) -> bool {
    remaining - MAX_CHARGE == remaining
}

/// One budgeted solve per item, outputs in item order. The serial path stops at the first
/// error and runs at most two solves at once. A finite budget runs serially: each solve starts
/// from what the solves before it left.
pub(super) fn try_map_budgeted<T: Sync, R: Send>(
    threads: FitThreads,
    remaining: &mut f64,
    items: &[T],
    task: impl Fn(&T, &mut f64) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    if unbounded(*remaining) {
        let start = *remaining;
        let solve = |item: &T| {
            let mut local = start;
            task(item, &mut local)
        };
        if let Some(outputs) = concurrent(threads, items, &solve) {
            return outputs.into_iter().collect();
        }
    }
    items.iter().map(|item| task(item, remaining)).collect()
}

/// Rows per chunk of an ordered row visit. A linearization row with its curvature and
/// preconditioner-group contributions holds a few hundred KiB.
const CHUNK_ROWS: usize = 8;

/// Whether [`ordered_chunks`] over `rows` rows runs on worker threads.
pub(super) fn concurrent_rows(threads: FitThreads, rows: usize) -> bool {
    cfg!(all(feature = "parallel", not(target_arch = "wasm32")))
        && threads.0.get() > 1
        && rows > CHUNK_ROWS
        // Campaign capture keeps its scope stack in a thread-local sink.
        && !crate::fit::endpoint::enabled()
}

fn chunk_range(rows: &Range<usize>, chunk: usize) -> Range<usize> {
    let start = rows.start + chunk * CHUNK_ROWS;
    start..(start + CHUNK_ROWS).min(rows.end)
}

/// Runs `produce` over consecutive [`CHUNK_ROWS`]-row chunks of `rows` on up to `threads` worker
/// threads and passes each output to `consume` in row order, with at most two chunks per worker
/// produced ahead of it. The visit stops at the first `None` from `consume` and returns it.
#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
pub(super) fn ordered_chunks<C: Send>(
    threads: FitThreads,
    rows: Range<usize>,
    produce: &(dyn Fn(Range<usize>) -> C + Sync),
    consume: &mut dyn FnMut(C) -> Option<()>,
) -> Option<()> {
    use std::any::Any;
    use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

    fn wait_on<'a, T>(changed: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
        changed.wait(guard).unwrap_or_else(PoisonError::into_inner)
    }

    struct State<C> {
        next: usize,
        consumed: usize,
        ready: Vec<Option<C>>,
        stop: bool,
        panic: Option<Box<dyn Any + Send>>,
    }

    let chunks = rows.len().div_ceil(CHUNK_ROWS);
    let workers = threads.0.get().min(chunks);
    let window = 2 * workers;
    let state = Mutex::new(State {
        next: 0,
        consumed: 0,
        ready: (0..window).map(|_| None).collect(),
        stop: false,
        panic: None,
    });
    let changed = Condvar::new();
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);
    let parent = tracing::Span::current();
    let work = || {
        loop {
            let chunk = {
                let mut guard = lock();
                loop {
                    if guard.stop || guard.next >= chunks {
                        return;
                    }
                    if guard.next < guard.consumed + window {
                        break;
                    }
                    guard = wait_on(&changed, guard);
                }
                guard.next += 1;
                guard.next - 1
            };
            let range = chunk_range(&rows, chunk);
            let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                parent.in_scope(|| produce(range))
            }));
            let mut guard = lock();
            match output {
                Ok(output) => guard.ready[chunk % window] = Some(output),
                Err(panic) => {
                    guard.stop = true;
                    guard.panic.get_or_insert(panic);
                }
            }
            drop(guard);
            changed.notify_all();
        }
    };
    std::thread::scope(|scope| {
        let spawned: Vec<_> = (0..workers)
            .filter_map(|_| {
                std::thread::Builder::new()
                    .name("joint-rows".to_string())
                    .spawn_scoped(scope, work)
                    .ok()
            })
            .collect();
        if spawned.is_empty() {
            for chunk in 0..chunks {
                consume(produce(chunk_range(&rows, chunk)))?;
            }
            return Some(());
        }
        let consumed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for chunk in 0..chunks {
                let output = {
                    let mut guard = lock();
                    loop {
                        if let Some(panic) = guard.panic.take() {
                            drop(guard);
                            std::panic::resume_unwind(panic);
                        }
                        if let Some(output) = guard.ready[chunk % window].take() {
                            guard.consumed = chunk + 1;
                            break output;
                        }
                        guard = wait_on(&changed, guard);
                    }
                };
                changed.notify_all();
                consume(output)?;
            }
            Some(())
        }));
        lock().stop = true;
        changed.notify_all();
        for handle in spawned {
            if let Err(panic) = handle.join() {
                std::panic::resume_unwind(panic);
            }
        }
        consumed.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

#[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
pub(super) fn ordered_chunks<C>(
    _threads: FitThreads,
    rows: Range<usize>,
    produce: &(dyn Fn(Range<usize>) -> C + Sync),
    consume: &mut dyn FnMut(C) -> Option<()>,
) -> Option<()> {
    for chunk in 0..rows.len().div_ceil(CHUNK_ROWS) {
        consume(produce(chunk_range(&rows, chunk)))?;
    }
    Some(())
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
fn concurrent<T: Sync, R: Send>(
    threads: FitThreads,
    items: &[T],
    task: &(dyn Fn(&T) -> R + Sync),
) -> Option<Vec<R>> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    const FAMILY_SOLVE_SLOTS: usize = 2;
    let workers = threads.0.get().min(FAMILY_SOLVE_SLOTS).min(items.len());
    // Campaign capture keeps its scope stack in a thread-local sink.
    if workers < 2 || crate::fit::endpoint::enabled() {
        return None;
    }
    let parent = tracing::Span::current();
    let next = AtomicUsize::new(0);
    let drain = || {
        let mut done = Vec::new();
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(index) else {
                break;
            };
            done.push((index, parent.in_scope(|| task(item))));
        }
        done
    };
    let mut slots: Vec<Option<R>> = items.iter().map(|_| None).collect();
    std::thread::scope(|scope| {
        let spawned: Vec<_> = (1..workers)
            .filter_map(|_| {
                std::thread::Builder::new()
                    .name("family-solve".to_string())
                    .spawn_scoped(scope, drain)
                    .ok()
            })
            .collect();
        let mut finished = vec![drain()];
        for handle in spawned {
            finished.push(
                handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            );
        }
        for (index, output) in finished.into_iter().flatten() {
            slots[index] = Some(output);
        }
    });
    slots.into_iter().collect()
}

#[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
fn concurrent<T, R>(
    _threads: FitThreads,
    _items: &[T],
    _task: &(dyn Fn(&T) -> R + Sync),
) -> Option<Vec<R>> {
    None
}
