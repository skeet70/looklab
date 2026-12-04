# Fit capture and replay

Build from the checkout that will produce the captures. Neither feature is enabled in the packaged worker.

```sh
repo=$(pwd -P)
nix develop "$repo#default" -c tools/build.sh --origin "$repo" --lane native -- \
  cargo build --locked --release -p looklab-worker --features fit-replay
nix develop "$repo#default" -c tools/build.sh --origin "$repo" --lane native -- \
  cargo build --locked --release -p looklab-fit --features replay --example hier_replay
```

## Capture a real refit

Use a coherent SQLite backup with copies of the runtime roots (`blobs`, `data`, `community`, `site`). Have a ready `nightly_refit` job in the copy. Use a fresh private capture directory on a volume with room for the input samples, weights and post-joint fallback problem data. Captures contain private evidence and contributor IDs. Never publish or share them as ordinary logs.

```sh
# Set sandbox to the absolute path of the copied runtime state.
capture_dir="$sandbox/fit-captures"
mkdir -m 700 "$capture_dir"

systemd-run --user --collect \
  --setenv="LOOKLAB_FIT_CAPTURE_DIR=$capture_dir" \
  -p CPUAffinity=2-3 \
  "$repo/target/release/looklab-worker" --lane fit --once --fit-threads 2 \
  --db "$sandbox/looklab.sqlite3" --blobs "$sandbox/blobs" \
  --data "$sandbox/data" --manuals "$sandbox/data/manuals" \
  --transforms "$sandbox/data/transforms" --snapshot-dir "$sandbox/community" \
  --site "$sandbox/site"
```

`--once` drains ready jobs in the fit lane. The journal links each `fit replay snapshot captured` line to its fit. Filenames share a `<pid>-<call-number>` stem:

| Suffix | Contents |
|---|---|
| `.hierarchical.cbor` | Full hierarchical call, including any supplied resume state. |
| `.realizations.cbor` | Full pinned-family realization call, including any supplied resume state. |
| `.post-joint.cbor` | Hierarchical state after the last component write-back. Starts at probe binding, then runs held-out folds, recipe fitting, pins, body certification and assembly. |
| `.sha256` | Digest of the successful original call's result. A hierarchical call and its post-joint snapshot share this digest. |

A snapshot is available as soon as its phase boundary is reached. The digest appears only when the call succeeds. Files are local to the capturing source version; replay only trusted files from the same source tree. Each snapshot is standalone. Capture I/O is synchronous and a write failure stops the captured call.

## Replay under the worker's memory limits

```sh
# Set capture to the absolute path of one .cbor file.
systemd-run --user --wait --collect --pipe \
  -p MemoryAccounting=yes -p MemoryMax=2.5G -p MemoryHigh=2G -p MemorySwapMax=0 \
  -p CPUAffinity=2-3 \
  "$repo/target/release/examples/hier_replay" "$capture" 2
cat "${capture%.*.*}.sha256"
```

Choose CPUs that are free on the replay host. The example prints Linux `getrusage(RUSAGE_SELF)` peak RSS in KiB, total wall time, snapshot load time and phase time. `systemd-run --wait` also reports the cgroup memory peak, which includes file cache charged to the unit. Neither metric subtracts snapshot loading or hashing, and neither includes the worker's database, pool preparation or allocator history. The digest hashes the complete binary CBOR result, including each family's encoded Look, probe uncertainty, held-out evidence, certificate outcomes and realization states.

Capture loading reconstructs shared sample and weight buffers by value. Replay memory is not an end-to-end worker memory estimate.

## Synthetic proof

```sh
nix develop "$repo#default" -c tools/build.sh --origin "$repo" --lane native -- \
  env CARGO_PROFILE_TEST_OPT_LEVEL=3 cargo test --locked -p looklab-fit --lib --features replay,synth \
  hierarchical::replay::tests -- --nocapture
```

The tests compare full hierarchical, post-joint and pinned realization replays at 1, 2 and 8 threads with their original run digests. The controlled fixture also has recipe evidence and a resumed pinned call. Capture bytes round-trip exactly, including signed zero and non-finite IEEE-754 encodings in the float codec test.
