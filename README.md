# looklab

A tool, and eventually a web app, for **measuring camera "looks" (film simulations, picture profiles, LUTs) rigorously, and telling you how to reproduce a target look on your own camera**.

- Build a **target look** from RAW+JPEG pairs attested to use a given sim. Data can come from one camera or be crowdsourced from many, so the look is separated from any single sensor.
- **Compare** any two looks in a perceptual appearance space (CAM16-UCS), broken down into tone, neutral tint, chroma, hue and lightness components, with uncertainty.
- **Match** a look on another body. You get either the best in-camera settings for stock firmware, or an exact LUT/curve bundle for firmware that can load one.

The design keeps one canonical Look per native family, with versioned camera-specific realizations rather than separate camera-specific targets. Contribution intake stays broad; publishable experimental camera mappings are usable without claiming unmeasured settings or cross-body generalization. Qualification advances through scoped evidence and the worker, not a hand-maintained camera allowlist. See the [architecture](docs/01-architecture.md#shared-targets-and-camera-realizations), [qualification lifecycle](docs/05-trust-and-integrity.md#8-release-gates-and-rollback) and [release boundaries](docs/09-roadmap.md). These are design requirements, not a claim that the current fitter has passed its numerical gates.

## Build storage

Run builds through `nix develop` from a checkout. The development shell uses two shared build roots in the main checkout: `target/` for native Cargo commands and `target-ui/` for the UI lane. Linked worktrees reuse those same directories; Cargo may select either shared root for its lane.

Cargo serializes competing builds with its existing locks. Wait rather than creating per-agent or per-task build directories. The shell refuses inherited roots outside those two locations, and refuses non-empty local `target/` or `target-ui/` storage in a linked checkout, including symlinks to non-shared storage. Unset stale `CARGO_TARGET_DIR` and `LOOKLAB_UI_TARGET_DIR` overrides before re-entering. An exceptional isolated build requires `LOOKLAB_ISOLATED_BUILD_OWNER` naming its cleanup owner; the owner retires that storage when the task ends. These guards do not delete anything.

Source-view ancestry checks protect marked views and active or configured build lanes. An unrelated, unlocked `source.lock` file does not reserve its neighboring directories.

The integration owner runs the workspace-wide gates once after combining changes. Delegated tasks run targeted crate or test checks for their slice and hand off their results. Keep one build owner per shared root; redundant Cargo commands queue behind the same locks. Use the checked-in profiles rather than per-agent profile overrides.

Native dev and test builds keep line-table debug information for source-line backtraces rather than full type and variable information. For a debugging session that needs locals or types, use Cargo's `CARGO_PROFILE_DEV_DEBUG=full` or `CARGO_PROFILE_TEST_DEBUG=full` override. Return to the checked-in defaults afterward; do not make full debug output a per-agent build default.

The development shell and release packages read `rust-toolchain.toml`. Keep its compiler at or above the workspace's `rust-version`; a compiler upgrade may also require updating the `rust-overlay` lock input.

After merging or abandoning an agent task, stop its builds and services, remove any isolated build caches it created, and remove its clean worktree with `git worktree remove <path>`. Preserve uncommitted, untracked and unmerged work. The integration owner is responsible for this cleanup.

UI build directories can contain `stub-state/`, including a local database and server secret. Preserve that state before retiring a UI build directory, and never delete a build directory while another task is using it.

Do not copy build roots into another checkout. Use a source-only linked worktree and the shared roots, or the Nix release package whose fileset excludes build caches. In older topic checkouts, enter the current main checkout's shell explicitly with `nix develop /absolute/main/checkout#default -c COMMAND` to use its current admission policy.

## Build pipelines

CI has independent `lint`, `native`, `wasm release`, targeted trust-policy and browser error-reporting lanes. The required `ci` check succeeds only when every required lane succeeds. Compact real fitter-to-trust integration runs in the **Pre-release integration** workflow on `v*` tags or manual dispatch, not on ordinary pushes and pull requests. Native tests explicitly enable `looklab-fit/synth`. Ordinary CI runs only tests that finish within 120 s when run alone at `CARGO_PROFILE_TEST_OPT_LEVEL=3`; longer fit recovery and end-to-end fit cases require `looklab-fit/long-tests` or `looklab-cli/long-tests` and run before releases. Prep and scene WASM are built and validated before tests, which consume those artifacts without invoking Cargo.

Native CI sets `CARGO_PROFILE_TEST_OPT_LEVEL=3` for the workspace test command and its compiler-cache restore/save steps. Debug assertions and overflow checks remain enabled. The override does not affect Pages, WASM product builds or the local default test profile. Local numerical tests can use the same override through `nix develop -c env CARGO_PROFILE_TEST_OPT_LEVEL=3 cargo test -p looklab-fit --features synth`.

Pages generates release site data and release worker WASM in parallel. The UI job downloads both products and their receipts from the same run, verifies them, then builds the release preview. Worker optimization, UI `-Oz`, release LTO and the `/looklab/` public URL are unchanged.

Cargo caches are partitioned by build family, toolchain, lock/configuration and compiler flags; incremental directories and local stub state are excluded. Cache saves are restricted to `main`. CI saves compiler artifacts after failed gates unless cancelled; generated products are saved only after their producer succeeds. Generated-product caches are hints: source/tool/profile identities, output hashes and artifact policy are checked before reuse.

Nix uses public binary substituters rather than a per-store GitHub Actions cache proxy. Synthetic trust jobs skip RAW fixture downloads.

`tools/build_products.py` owns worker and site-data freshness. Receipts and shared writer locks live under the main checkout's `target/build-products/`. Worker inputs include the local Cargo source closure and the explicit compile-time input trees; data also binds the fetched scene sources. CSS and UI-only source edits do not invalidate these products. New include targets or generator modules outside the supported input selection fail closed; extend the selection in that helper when adding them. Run `nix develop -c python3 -m unittest discover -s tools/tests -v` for the isolated cache-boundary tests.

Full-scale fitting studies and the growing-pool trust harness require an explicit maintainer request. They are excluded from default features and ordinary CI. Use the manually dispatched **Full-scale validation** workflow, or its local command in [trust validation tiers](docs/05-trust-and-integrity.md#10-red-team-harness-required-ci). There is no automatic scheduled or release full-scale run. Agents may recommend a run for affected behavior but must not launch it without that request; `cargo test --all-features` also opts into full-scale targets.

The noisy tone-recovery study fits two 20-image × 10,000-sample datasets and also requires `looklab-fit/full-scale`. Its coverage helper is compiled only with that feature.

Before publishing a release, push its `v*` candidate tag or manually dispatch **Pre-release integration** for the release commit, and require the compact, worker, long fit and long CLI integration jobs to pass. None of them enables full-scale studies. Ordinary CI eligibility requires approximately two minutes or less of total integration-job wall time.

The compact and worker jobs run under the `pre-release` nextest profile in `.config/nextest.toml`, which reports a test as slow every 60s and terminates it after 30 periods, and carry job-level `timeout-minutes` (30 for compact, 120 for worker). The long fit jobs run under the `long` profile, which reports a slow case every 60s and terminates it after 330 periods, and carry timeouts sized from the release measurement (120 for the core shard, 360 for model error A, 300 for model error B, 60 for the CLI cases). A timed-out case is a failure; the limits only stop a case that makes no progress from consuming the job. The 30-minute per-test limit is sized against the slowest case measured on the current tree, `match_bundle::publish_writes_a_bundle_with_the_sims_published_at_each_release` at 13m 41s for two non-converged fits over 16,800 samples each. The worker test helper's queue drain also fails after 64 jobs or 15 minutes of drain time instead of spinning on a job that re-enqueues itself.

Worker tests retain fit-free or budget-short-circuit cases across `worker.rs` and `lut_rebase.rs` in ordinary CI, plus separate supersession coverage. Fitter-dependent cases across `worker.rs`, `lut_rebase.rs` and `match_bundle.rs` require `looklab-worker/integration` and run before releases with their original fixtures and assertions. The ignored 1,000-image benchmark and fixture-convergence diagnostic additionally require `looklab-worker/full-scale`.

The [worker pre-release job at `ffd2b6f`](https://github.com/skeet70/looklab/actions/runs/42349668698/job/128334912333) selected 27 cases and was canceled after 6h 00m 17s. Four cases passed, two failed and 21 had no completed result; no final test summary was produced. The expanded 50-case selection at `c90496d` compiled and listed. A later local pre-release run on frozen revision `44851fc0` completed 162 cases with zero failures, timeouts or errors; two explicitly excluded cases passed separately after their fixes. This is historical verification, not a green pre-release gate on the current integrated tree.

In the earlier follow-up measurement, rerunning the four cases that were still running at cancellation, one per process in release with `LOOKLAB_TIMING`, `LOOKLAB_FIT_DIAG` and `LOOKLAB_MODEL_ERROR_DIAG` set and a 20-minute cap, completed each in 31s to 184s; none re-drained the job queue. Two stopped at `converged == false` in the native fit (143 and 131 sweeps). Two converged the main fit and failed model-error cross-validation with `Fit(NoModelErrorEvidence)` after a held-out fold or its nuisance conditioning did not converge. No version was published in these cases.

| Compact integration measurement | Total job | Test execution | Evidence |
|---|---:|---:|---|
| Initial ordinary-CI placement | 2m 53s | 11.809s | [Successful measured job](https://github.com/skeet70/looklab/actions/runs/42342765350/job/128313878421); exceeds the ordinary-CI budget |
| Pre-release workflow, cold integration compiler cache | 2m 47s | 18.576s | [Successful manual smoke](https://github.com/skeet70/looklab/actions/runs/42343763203); no release published |
| After the numerical application migration | 4m 40s | 125.517s | [Failed compact job](https://github.com/skeet70/looklab/actions/runs/42349668698/job/128334912687), `MissingProbe(0)`; not a passing integration result |

The compact contract performs one real fit over 3 images × 500 samples. Supported output publishes, and a constructed historical anchor mismatch is rejected.

The long fit tier moves 32 cases: 29 in `looklab-fit` behind `long-tests` and 3 in `looklab-cli` behind `long-tests`. The release measurement at `1d66d2f` used 8 threads under ambient load of 25 to 35; four-core walls are modeled from the measured per-test times, and the CLI wall was measured. The shard selections also run the fast cases in the same test targets. Two controlled cases ran for over 6 h in release and were stopped at the job bound; each may fit a dedicated job, but neither completed inside the bound, so they run locally before a release and are not in the workflow.

| Long fit tier, release at `1d66d2f` | Selected cases | Test time | Four-core wall | Job timeout |
|---|---:|---:|---:|---:|
| `long_fit_core` | 31 | 2 h 51 m | 43 min | 120 min |
| `long_fit_model_error_a` | 3 | 11 h 55 m | 4 h 49 m | 360 min |
| `long_fit_model_error_b` | 12 | 13 h 18 m | 4 h 06 m | 300 min |
| `long_cli` | 3 | 22 m 05 s | 14 m 04 s, measured | 60 min |
| Local controlled cases | 2 | over 6 h each at load 25 to 35, stopped at 6 h | not in the workflow | none |

Build measurements on 2026-11-06 and 2026-11-07 used application commit `c10b5d2` plus build, fitting-performance and test-tier changes, excluding concurrent uncommitted application edits. Pages times cover the build critical path, not deployment:

| Pages run | Elapsed | Evidence |
|---|---:|---|
| Original pipeline | 22m 42s | [Baseline](https://github.com/skeet70/looklab/actions/runs/42109884751) |
| New pipeline, first Cargo/product cache population | 16m 34s | [Cold run](https://github.com/skeet70/looklab/actions/runs/42180363234) |
| New pipeline, warm caches before host-cache correction | 8m 13s | [Warm run](https://github.com/skeet70/looklab/actions/runs/42182424417) |
| New pipeline, warm host and WASM UI cache | 7m 32s | [Exact-source rerun](https://github.com/skeet70/looklab/actions/runs/42192708299/attempts/2) |
| Main, unchanged Rust source | 6m 48s | [Successful deployment](https://github.com/skeet70/looklab/actions/runs/42262170856) |
| Main, changed fitting Rust source | 12m 25s | [Successful deployment](https://github.com/skeet70/looklab/actions/runs/42271818181), not an unchanged-source warm run |
| Main, guarded Hessian and input/scoring reuse | 12m 28s | [Successful deployment](https://github.com/skeet70/looklab/actions/runs/42286293145), changed Rust source |
| Main, unchanged Rust source after scheduling-only change | 7m 25s | [Successful deployment](https://github.com/skeet70/looklab/actions/runs/42293118758), warm generated products |
| Main, initial test-tier feature split | 12m 40s | [Successful deployment](https://github.com/skeet70/looklab/actions/runs/42342765369), changed Cargo feature manifests |
| Main, final compact-integration placement | 6m 57s | [Successful deployment](https://github.com/skeet70/looklab/actions/runs/42343683442), generated products reused |

The corrected warm UI run restored its populated host/WASM cache and recompiled only workspace crates; no third-party dependencies recompiled.

After the numerical application migration, Pages at [`fc7b15e`](https://github.com/skeet70/looklab/actions/runs/42348942720) and [`ffd2b6f`](https://github.com/skeet70/looklab/actions/runs/42349625376) failed site-data generation with `sunlit-negative: fit did not converge after 186 evaluations`; neither deployed. The subsequent test-only `3283f16` and `c90496d` Pages duplicates were canceled. The successful timings above do not establish current-application deployment latency.

Local pipeline measurements used the same application base and retained the existing shared dependency cache. This was not an empty-cache build or an old/new pipeline comparison. Both passes included source capture, data handling, stub compilation, workers, the UI build and CSS publication.

| Local pass | Elapsed |
|---|---:|
| First pass, generated products missing | 7m 02s |
| Unchanged pass, verified products reused | 7.10s |

The first test-tier runs retained the existing native `opt-level=1` profile and enabled `--no-fail-fast`. They continued past the known CLI failure and exposed additional failures in card determinism, committed probe YAML and the worker firmware proposal:

| Test-tier CI configuration before native optimization | Elapsed | Evidence |
|---|---:|---|
| Targeted trust plus compact integration | 43m 17s | [Completed run](https://github.com/skeet70/looklab/actions/runs/42342765350), native lane dominated |
| Compact integration moved to pre-release | 37m 59s | [Completed run](https://github.com/skeet70/looklab/actions/runs/42343683475), all 129 targeted trust cases passed |

These are failed-run measurements on separate runner allocations, not a controlled speed comparison or a green-CI result. WASM release passed in both runs.

After the application migration, actual CI results were:

| Revision | CI wall time | Native compilation | Native passed | Native failed | Native ignored |
|---|---:|---:|---:|---:|---:|
| [`3283f16`](https://github.com/skeet70/looklab/actions/runs/42350900059) | 2h 11m 51s | 9m 42s | 1,093 | 58 | 2 |
| [`c90496d`](https://github.com/skeet70/looklab/actions/runs/42362185273) | 1h 08m 35s | 8m 35s | 1,091 | 38 | 1 |

Both runs completed 144 test/doctest summaries, passed targeted trust and WASM release, and failed native tests and lint formatting. Twenty failed worker cases moved into pre-release integration; they were not fixed or deleted. The remaining 38 failure names were unchanged. Runner allocations and cache outcomes differ; this is not a controlled optimizer benchmark or a green-CI result.

| Slow test binary at `3283f16` | Passed | Failed | Ignored | Test execution |
|---|---:|---:|---:|---:|
| `looklab-fit --test model_error` | 2 | 12 | 0 | 1,981.62s |
| `looklab-worker --test lut_rebase` | 3 | 16 | 0 | 1,328.07s |
| `looklab-worker --test match_bundle` | 0 | 4 | 1 | 1,238.69s |

The model-error failures returned `NoModelErrorEvidence`; at `c90496d`, that binary still took 1,492.74s with two passed and twelve failed. These measurements include application changes absent from the earlier test-tier runs. The nine ordinary `worker.rs` cases passed in the measured runs.

Historical full CI measurements below predate the test-tier split. They used the same application base and failed Clippy, the CLI E2E flow and 10 release trust red-team cases:

| CI configuration | Elapsed | Evidence |
|---|---:|---|
| Three lanes, unsharded release trust suite | 52m 41s | [Pre-shard run](https://github.com/skeet70/looklab/actions/runs/42180330465) |
| Four trust shards, first trust compiler-cache population | 40m 08s | [Sharded run](https://github.com/skeet70/looklab/actions/runs/42190766989/attempts/1) |
| Four trust shards, cache-populated rerun with HTTP 429 restore failures | 38m 26s | [Same-source attempt 2](https://github.com/skeet70/looklab/actions/runs/42190766989/attempts/2), not a fully warm comparison |
| Four trust shards with exact-order covariance/pass reuse | 25m 26s | [Pushed-main run](https://github.com/skeet70/looklab/actions/runs/42271818190), same 124 passed and 10 failed |
| Four trust shards with guarded Hessian and input/scoring reuse | 27m 05s | [Pushed-main run](https://github.com/skeet70/looklab/actions/runs/42286293272), same 124 passed and 10 failed |
| Twelve trust shards, scheduling trial not retained | 25m 22s | [Measured trial](https://github.com/skeet70/looklab/actions/runs/42293118552), same 124 passed and 10 failed |

The sharded run executed all 134 release trust cases: 124 passed and 10 failed. Its required aggregate check stayed red. The CLI E2E failure also reproduced on unmodified `c10b5d2` with the original Wasmtime defaults. No successful same-source full-CI baseline is available; the failing native E2E binary prevents later workspace tests from running.

Eight count partitions still co-located the two longest cases. Twelve selected all 134 cases exactly once and separated those cases, but the measured critical path remained within the observed four-way range. That trial restored all twelve compiler caches with no HTTP 429 observed. Those full-scale CI measurements remained above twenty minutes and established no green-CI result; the validation-tier policy now removes full-scale execution from ordinary CI.

An isolated native-only [attempt 3](https://github.com/skeet70/looklab/actions/runs/42190766989/attempts/3) restored its compiler cache, compiled in 4m 44s, then hit the same CLI failure; the job took 13m 02s. After the timed runs, removing the per-store Nix cache proxy passed a [seven-runner setup/cache smoke](https://github.com/skeet70/looklab/actions/runs/42203798464): all seven compiler caches restored and all seven project toolchains ran, with no HTTP 429 observed. That smoke did not rerun the test suites or measure full-CI latency.

### Trust fitting performance

Cholesky updates and triangular solves interleave independent accumulators without changing their scalar reduction order. Hessian accumulation uses one triangle only when the initial matrix is bitwise symmetric; asymmetric matrices retain independent updates. The completed triangle is mirrored after the pass.

Image contexts store `2^exposure` once, and prediction-only evaluation constructs one `LookInput` per sample. Model-error held-out scoring computes predictions without unused Jacobians. Fit options, sample counts, seeds, stopping criteria and acceptance thresholds are unchanged.

The complete thin-root scenario ran all ten releases on the same workstation:

| Application/performance revision | Elapsed, compilation excluded | Peak RSS |
|---|---:|---:|
| `c10b5d2` | 22m 31s | 424 MiB |
| `35f282a` | 17m 26s | 428 MiB |
| `3a9c6c8` | 17m 41s | 395 MiB |
| Guarded Hessian and input/scoring reuse | 15m 01s | 465 MiB |

Every run retained the same 2/10 publication outcome and first over-ceiling shift `2.102994928935835`. These are separate runs with concurrent workstation activity; scheduling, clock frequency and allocator residency were not controlled. They do not establish green-CI latency.

Three alternating baseline/candidate pairs also exercised converged public fits with default options on 3 images × 1,600 samples and 20 images × 200 samples, using seeds 14 and 71. All six executions returned byte-identical full `FitResult` debug outputs, including probe uncertainties. The new mathematical boundary tests cover inverse batch tails and prefilled asymmetric Hessians.

## Local site

From the repository root, run `site/scripts/dev.sh`. It enters `nix develop`, captures source files, builds the data, stub, workers and UI, then serves the UI at <http://localhost:8081/>. A TCP proxy forwards that public origin to the stub on 8098. Set `LOOKLAB_DEV_PORT` and `LOOKLAB_DEV_API_PORT` to move the public and stub ports, and `LOOKLAB_UI_TARGET_DIR` with a named `LOOKLAB_ISOLATED_BUILD_OWNER` to move the UI root, for example `LOOKLAB_ISOLATED_BUILD_OWNER=local-dev LOOKLAB_UI_TARGET_DIR=/var/tmp/looklab-dev/target-ui LOOKLAB_DEV_PORT=8099 LOOKLAB_DEV_API_PORT=8100 site/scripts/dev.sh`. API routes use the `looklab-server` router: nonces, passkey registration, sessions, uploads, proposals and moderation use the SQLite database at `looklab.sqlite3`, the blob store and the community snapshot under the stub state directory. The stub adds static assets and the `__stub` role grants below. Passkeys use the public port origin. The launcher exclusively locks its UI target root. SIGTERM, SIGINT and SIGHUP stop builds, the stub, proxy and stylesheet watcher; no TTY is required.

The captured source view, served distribution and persistent `stub-state/` live in `target-ui/`. Set `LOOKLAB_UI_TARGET_DIR` with `LOOKLAB_ISOLATED_BUILD_OWNER` for a named custom UI root. The stable `target-ui/source/` view uses copied or reflinked files, not hardlinks to active sources; compiler artifacts still share `target-ui/`. Native captured builds similarly use `target/source/` and the shared `target/` cache. Lane locks serialize capture and builds without locking writers in the checkout. `site/scripts/build-site.sh --dist <dir> [--release] [--public-url <prefix>]` builds the UI with cargo-leptos `--split --frontend-only` and assembles the distribution; the dev loop calls it with the `web-dev` profile: no debug information, incremental compilation, 256 codegen units and dependency optimization at level 1. Its Cargo build runs offline after the native stub resolves dependencies. Missing or stale workers are rebuilt in release and validated. Use `nix develop -c sh site/scripts/wasm-assets.sh --force --scene` to force only the scene worker, or omit the selector for all workers.

Unchanged source bytes retain their view mtimes. Changed inputs receive fresh mtimes even when checkout timestamps were preserved; an older capture policy is refreshed once on cutover.

Captured builds use a source-view-specific `RUSTC_WORKSPACE_WRAPPER` launcher in the shared target root. Workspace artifacts cannot be reused from raw Cargo builds or another captured view; registry dependency artifacts remain shared. An existing `RUSTC_WORKSPACE_WRAPPER` environment setting is chained through the launcher. Configure custom workspace wrappers through that environment setting for captured builds; the runner reserves Cargo's workspace-wrapper slot.

Stylesheet edits publish directly to the served distribution and repaint open pages through a development-only stamp poller, without Cargo, wasm-bindgen or wasm-opt. Other source edits queue the latest generation: the current captured build finishes rather than restarting when another agent writes a file. The last successful distribution and stub remain available during builds; failed builds wait for the next edit instead of retrying unchanged inputs. Successful publication exchanges the distribution and installs the matching stub/body metadata, with rollback on failure. Tests, benches and Markdown do not queue UI builds. Restart after changing launcher/helper logic. `site/scripts/dev.sh --once` builds and serves exactly one captured generation while retaining live CSS updates.

On 2026-11-06 a warmed isolated loop (`--reuse-data`, `LOOKLAB_DEV_PORT=8099`, Chromium at 1280 px) showed a `site/styles.css` edit in 0.24 s and a one-line page edit in 40.3 s, both inside the 60 s target.

Release photo previews load the verified thumbnail before preparing the full scene. Full-size RGB16 PNG decoding and interpolation-sample construction run in an import-free scene worker using the same scalar Rust code as the reference path. The main thread validates the transferred prepared samples, renders the LUT and paints the canvas. Home, Look and Compare keep the current viewer while upgrading; a pinned match displays the target look while the settings worker runs. Browse requests omit matching covariance/model files, and prepared scenes are reused across routes. The release profile retains optimization level 3, LTO and one codegen unit; cargo-leptos applies `wasm-opt -Oz` to the UI wasm and every split chunk. Prep and match worker build settings are unchanged.

To refresh the release preview served from `/tmp/looklab-release-dist` on port 8082, run `nix develop -c tools/build.sh --lane ui -- sh -c 'sh site/scripts/site-data.sh --release && LOOKLAB_PREVIEW=1 sh site/scripts/build-site.sh --release --dist /tmp/looklab-release-dist'` from the repository root. Data, workers and UI then use one captured generation. The existing preview service picks up that directory without a restart.

Measure empty-cache Chromium navigation to the first photo and full-size upgrade from the repository root:

```sh
nix develop -c env \
  PLAYWRIGHT_MODULE="$(nix eval --raw nixpkgs#playwright-driver)/index.mjs" \
  PLAYWRIGHT_BROWSERS_PATH="$(nix eval --raw nixpkgs#playwright-driver.browsers)" \
  node site/scripts/first-photo.mjs
```

The benchmark writes timestamps, resource transfers, stage timings and screenshots to `/tmp/looklab-first-photo`. `LOOKLAB_PERF_ORIGIN`, `LOOKLAB_PERF_DIST` and `LOOKLAB_PERF_OUT` override the origin, distribution and output directory. Set `LOOKLAB_PERF_TRACE=1` for separate diagnostic Chromium traces with WASM compilation, instantiation and rendering events; use an untraced run for the timing comparison. The targets are a first photo below 2 s on localhost and LUT application below 200 ms. The first photo on a pending match is its verified target, not a completed settings prediction. The UI ships a first chunk plus lazily loaded route chunks, and every lazy chunk is prefetched once after the first page paints and the main thread goes idle. cargo-leptos runs the split between Cargo and wasm-bindgen.

The photo benchmark also reports main-thread long tasks between first-photo and full-size-scene paint. With the same Playwright environment, `node site/scripts/scene-worker-check.mjs` compares the prepared sample bytes and rendered RGBA bytes against the UI-compiled main-thread Rust reference on all nine published scenes. It verifies the index, scene PNGs and LUT hashes and writes `/tmp/looklab-scene-worker-check/parity.json`.

For a local workspace run, use `nix develop -c tools/build.sh`. It captures one source generation, prepares prep/scene/match WASM, then runs `cargo test --locked --workspace --features looklab-fit/synth`. A targeted command runs exactly as supplied, for example `nix develop -c tools/build.sh -- cargo test --locked -p looklab-fit --features synth --test sample_trust`. Use `--lane ui -- <command>` when a captured command needs the shared UI build root. The prep, payload-verification, scene ABI and match-parity tests require fresh worker artifacts and only verify them; raw Cargo callers must first run `nix develop -c sh site/scripts/wasm-assets.sh --prep --scene --match` against the same source view. `nix develop -c cargo xtask prep-module` uses that producer. To check all workers without rebuilding, run `nix develop -c sh site/scripts/wasm-assets.sh --check`.

Each captured UI generation checks site-data freshness; `site/scripts/dev.sh --regen-data` forces its first data pass. `site/scripts/dev.sh --reuse-data` copies the checkout's `site/data` into the captured view instead of regenerating it. `site/scripts/site-data.sh` runs `site_data` and then `publish_match_fixture`, including the hidden synthetic-match end-to-end fixture. The default uses the optimized test profile; `--release` preserves the production generator profile. Each profile has a distinct receipt. To generate or check data without launching the site:

```sh
nix develop -c sh site/scripts/site-data.sh
nix develop -c sh site/scripts/site-data.sh --check
nix develop -c sh site/scripts/site-data.sh --release
```

The data wrapper accepts a destination directory in place of `site`, including a directory under `/tmp`. Generation stages on the destination filesystem and atomically exchanges the current data tree before sealing its receipt. Outside the launcher, `LOOKLAB_API_BASE` names the API origin at build time (unset: the page's own origin), and `LOOKLAB_PREVIEW=1` builds a server-less preview with uploads, proposals and moderation disabled. The launcher unsets both to use its local stub. The `Pages` preview workflow is manually dispatched; a dispatch on `main` deploys, and other branches build without deployment. Pushes do not run its synthetic fitting pipeline.

New stub profiles have no roles. For local moderation checks, POST `/api/__stub/moderator/{credential}` with the base64url credential ID. POST `/api/__stub/access/{credential}` with the JSON string `"moderator"`, `"admin"` or `"seeder"` to exercise the other review roles. Reload to refresh the role menu from the server. These two grant endpoints are the stub's only API additions; every other `/api/*` route reaches the `looklab-server` handler with its normal validation. A work-bearing sign-in creates the profile and mints the session; an upload returns just a contribution id. Contributions start pending and Your contributions lists them from SQLite. `site/checks/e2e.mjs --flow account` covers profile creation and work-based activation, local sign-out, sign-in again, independent browser sessions, global revocation and role refresh.

## Production launch

`deploy/run-local.sh` is the one-command local production shape: it incrementally builds development `looklab-server`, `looklab-worker` and the SPA from captured source generations, creates a private state directory under `${XDG_STATE_HOME:-$HOME/.local/state}/looklab`, runs `looklab-server init` (server secret, directories, migrations), starts the worker so it publishes a real catalog, then serves API, `/data` and the SPA together on <http://localhost:8080>. Data updates are served from the worker output, so a new publication does not require rebuilding the frontend. The production profile has no `/api/__stub/*` routes; `deploy/run-local.sh` uses only server routes.

The backend keeps SQLite, private blobs, the community snapshot, the server secret and the worker's publication tree under that state directory, with the worker root at `site/` and its served catalog at `site/data`. Do not serve the database, blob directory, secret, `data/bodies` source tree or fixture donation files: only `site/dist` and `site/data` are public. `nixosModules.looklab` (used by `nix/hosts/looklab-ovh.nix`) is the VM packaging: it builds the binaries and the SPA, runs the server and both worker units under one user and generates `/etc/looklab/looklab.toml` from the module options. `deploy/looklab.toml.example` lists every config key for containers, which run the same three processes (server, `--lane fit` worker, `--lane publish` publisher) on one persistent volume.

The Pages workflow remains a serverless preview by default; repository variable `LOOKLAB_PUBLIC_API_BASE` switches it to the split-origin build that reads the live root and catalog from that API. Health and readiness are `GET /healthz` and `GET /readyz`; readiness is 200 only when SQLite answers and, when `site.data_dir` is configured, the published `index.json` parses. `/data/site-root.json` advertises the SHA-256 of the bytes currently served at `/data/index.json`; a same-origin SPA verifies that root, while a serverless preview keeps the digest compiled into the wasm. A split-origin deployment must keep its static data hash-identical to the root the API advertises; the compiled pin applies only to the serverless preview. The trust boundary is the configured `origin`: clients trust it to name the current root but still verify every manifest, artifact and scene against it.

After the first person registers a passkey, grant the first admin with the packaged operator CLI: `looklab admin grant --db <path> --subject <internal-id> --role admin --reason "first admin bootstrap"` (the server binary also offers `bootstrap-admin --config <path> --credential <internal-id>`, or `--display-handle <name>` when exactly one active credential matches). The command writes the grant and its audit entry atomically; there is no unauthenticated grant endpoint. Set `origin` and `rp_id` to the final public hostname before inviting anyone, because passkeys are bound to the RP ID. DNS, TLS and host provisioning are operator steps, not repository actions.

Full volumes, environment variables, domain steps, sizing, smoke commands and restart checks are in [docs/ops/deployment.md](docs/ops/deployment.md). Litestream replication is in [docs/ops/litestream.md](docs/ops/litestream.md).

## Web-app error visibility

Server-backed builds automatically report browser console errors, uncaught exceptions, unhandled promise rejections and worker failures to a private, bounded diagnostic store. Reports identify the client build, route category and application code locations, without sending error messages, console arguments, photo data or private URLs. Serverless previews send nothing.

Read recent failures with `looklab-server client-errors --config /etc/looklab/looklab.toml --limit 50`, adding `--json` or `--release <build-id>` for agent use. Host database access is required; there is no public read API. See [operator commands and limits](docs/ops/deployment.md#browser-error-diagnostics) and the [privacy contract](docs/06-privacy-and-payload.md#11-automatic-error-diagnostics).

## Design docs

Read in order. These canonical documents own the design contracts; each is self-contained enough to hand to an implementer.

| # | Doc | What it covers |
|---|-----|----------------|
| 00 | [Overview](docs/00-overview.md) | Goals, non-goals, glossary, core principles |
| 01 | [Architecture](docs/01-architecture.md) | Crates, shared targets and camera realizations, client/server split, tech choices, licensing |
| 02 | [Color pipeline](docs/02-color-pipeline.md) | Input transforms, the Look model, fitting, evidence/qualification protocols, uncertainty, probes, diagnostics |
| 03 | [Data model](docs/03-data-model.md) | Entities, scoped revisions/reports/dependencies, firmware epochs, file formats, DB schema |
| 04 | [Matching & export](docs/04-matching-and-export.md) | Control schemas, control-response models, optimizer, firmware card format, software interface profiles, LUT baking |
| 05 | [Trust & integrity](docs/05-trust-and-integrity.md) | Tiers, reputation, weighting, caps, experimental isolation, automatic qualification/invalidation, release gates, rollback |
| 06 | [Privacy & payload](docs/06-privacy-and-payload.md) | What leaves the browser, metadata sanitization, payload inspector |
| 07 | [Contribution](docs/07-contribution.md) | The contribution ladder, capture protocols, detection |
| 08 | [UI](docs/08-ui.md) | Audiences, principles and vocabulary, pages, flows, visual system |
| 09 | [Roadmap](docs/09-roadmap.md) | Phases, tasks, acceptance criteria |
| 10 | [Open questions](docs/10-open-questions.md) | Decisions not yet made |
| | [References](docs/references.md) | Prior art and papers |

The reviewed [qualification implementation plan](docs/model-qualification-plan.md) retains integration rationale and acceptance cases. It does not replace the canonical contracts above.

Working conventions for implementers (human or agent): [AGENTS.md](AGENTS.md).

## License

Code: AGPL-3.0-or-later. Data and exports: see [01-architecture § Licensing](docs/01-architecture.md#licensing).
