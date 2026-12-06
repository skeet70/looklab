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

Use a coherent SQLite backup with copies of the runtime roots (`blobs`, `data`, `community`, `site`). For staged jobs after cutover, use ready calibration work for the affected component and lane, or ready family-update work for one family with its exact calibration pin present. Historical component captures used a ready `nightly_refit` job. Use a fresh private capture directory with room for input samples, weights and replay state. Captures contain private evidence and contributor IDs. Never publish or share them as ordinary logs.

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
| `.post-joint.cbor` | Historical component state after the last write-back. Starts at probe binding, then runs held-out folds, recipe fitting, pins, body certification and assembly. |
| `.sha256` | Digest of the successful original call's result. A hierarchical call and its post-joint snapshot share this digest. |

Staged calibration captures bind the native component inputs, work scope and resume state through certification, without a family probe, held-out or recipe publication phase. Family-update captures bind one family’s native inputs, exact calibration pin, solver state and publication inputs, including the held-out partition.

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

## Compare cohort members at their own pin

Use a finished run directory from a cold refit that published the private family fit inputs. The directory must contain the SQLite database and the same `blobs`, `data` and `community` roots used by the worker. The example opens the database read-only and does not persist the replay fits.

```sh
nix develop "$repo#default" -c tools/build.sh --origin "$repo" --lane native -- \
  cargo build --locked --release -p looklab-worker --features fit-replay --example conditional_replay

systemd-run --user --wait --collect --pipe -p CPUAffinity=2-3 \
  "$repo/target/release/examples/conditional_replay" "$run_dir" --fit-threads 2
```

The database defaults to `source.sqlite3` in the run directory; use `--db "$run_dir/looklab.sqlite3"` for other filenames. Use `--family provia` to replay one family or `--sweep-budget` to cap per-member solver work. Only run a finished copy with the refit inputs still present; the command checks the stored evidence and ordered fit rows against the reconstruction.

Each JSON line compares one cohort member's cold conditional native-stage fit with the native `family_update` revision at the same exact target and calibration pins. For historical targets it compares with the original native `component_joint` revision and holds that revision's body calibration fixed. It reports the absolute clip change, the largest per-image exposure and log white-balance changes, the largest CRM coefficient change, and the conditional objective at each point. The objective omits priors on fixed coordinates. Check `native_certified` before treating the conditional point as an optimum. Compare `objective_drop_nats` with the 1e-3 nat certificate threshold. A difference can reflect different caps, weights or training partitions when fitting the subject alone rather than with the cohort; the comparison is not independent qualification evidence.

## Synthetic proof

```sh
nix develop "$repo#default" -c tools/build.sh --origin "$repo" --lane native -- \
  env CARGO_PROFILE_TEST_OPT_LEVEL=3 cargo test --locked -p looklab-fit --lib --features replay,synth \
  hierarchical::replay::tests -- --nocapture
```

The tests compare full hierarchical, post-joint and pinned realization replays at 1, 2 and 8 threads with their original run digests. The controlled fixture also has recipe evidence and a resumed pinned call. Capture bytes round-trip exactly, including signed zero and non-finite IEEE-754 encodings in the float codec test.
