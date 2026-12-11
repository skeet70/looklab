# Deployment

The production process model is two native binaries over one local state directory: `looklab-server` owns the HTTP listener, SQLite, private blobs and the published data directory; `looklab-worker` runs fits and trust jobs, and the same binary as `looklab-publisher` runs static publication. All open the same SQLite file. There is no queue broker, object store or external cache. (`docs/ops/litestream.md` covers database replication.)

A host is one NixOS configuration that imports `nixosModules.looklab`. The module packages the server, the worker, the operator CLI and the SPA, runs the server and both worker units under a dedicated user, terminates TLS in Caddy and seeds the data tree. `nixosConfigurations.looklab-ovh` is the production host; a staging host or a second provider is another entry that imports the same module.

Production at <https://looklab.fujimod.com> serves the SPA, API and published data from the VPS on one origin. GitHub Pages is a separate preview, not production's frontend.

The module discards Caddy access and diagnostic logs. Server request logs contain status codes, not client addresses. A switch does not remove proxy log files retained from earlier deployments.

## Modes

- **Single origin (recommended).** The server serves `/api/*`, `/healthz`, `/readyz`, `/data/*` and the SPA from `site.dist_dir` and `site.data_dir`. Set `origin`/`rp_id` to the public site hostname and leave `cors_origins` empty. Passkeys, fetches and the publication-root endpoint are all same-origin.
- **Split origin.** The SPA lives on a static host or CDN; the API serves the live catalog and publication artifacts on another hostname. Build the SPA with `LOOKLAB_API_BASE=https://api.example`, configure the API's `site.data_dir`, and list the page origin in `cors_origins`. Set `origin` and `rp_id` to the public page hostname, not the API hostname. No cookies are issued; contributor and moderator sessions are `Authorization: Bearer` tokens, so CORS never needs credentials or a wildcard.
- **API only.** Set `services.looklab.site.distDir = null` and `services.looklab.site.dataDir = null`, and list the page origin in `corsOrigins`. Static pages and `/data` must come from elsewhere, and the SPA needs a compiled site-root pin or a split-origin root endpoint.
- **Distribution with baked data.** Point `site.distDir` at a distribution that carries its own `data/index.json`, as the Pages workflow builds one. The server advertises the baked root and serves it through the SPA fallback. The packaged `looklab-site` ships no baked data, so this mode needs a separately built distribution.

The browser trusts the configured API origin for the publication root: it fetches `/data/site-root.json` and rejects any `index.json` whose SHA-256 differs. The serverless preview keeps the digest compiled into the wasm. Artifacts remain verified against their manifests and manifests against the index, so a changing worker catalog is browsable without rebuilding the SPA or weakening hash checks.

The GitHub Pages workflow builds a serverless preview by default. Set the repository variable `LOOKLAB_PUBLIC_API_BASE` to the public API origin (for example `https://api.looklab.example`) to build the split-origin page instead: the workflow then drops `LOOKLAB_PREVIEW`, compiles `LOOKLAB_API_BASE`, and the deployed page reads the live root and catalog through that API. Keep the API's `origin` and `rp_id` on the Pages hostname and add the Pages origin to `cors_origins`.

## State and configuration

| Path | Contents | Access |
|---|---|---|
| `/var/lib/looklab/looklab.sqlite3` (+ `-wal`, `-shm`) | credentials, grants, contributions, jobs, audit log | private, never served |
| `/var/lib/looklab/blobs` | uploaded sample blobs and artifact bytes | private, never served |
| `/var/lib/looklab/community` | approved versioned community snapshots and private publication staging | private, never served directly |
| `/var/lib/looklab/server-secret` | 32 random HMAC bytes, mode 0600 | private, never served |
| `/var/lib/looklab/data` | seeded `data/` tree: bodies, transforms, interfaces, probes, card conformance vectors | read-only to the worker |
| `/var/lib/looklab/data/manuals` | documentation-derived camera catalog, refreshed from `looklab-manuals` | read-only to the worker |
| `/var/lib/looklab/data/scenes` | prepared CC0 photo scene PNGs and their provenance index | read-only to the worker |
| `/var/lib/looklab/site` | worker publication root (`--site`) | worker writes, not served |
| `/var/lib/looklab/site/data` | published data tree | public under `/data/` |
| `/var/lib/looklab/site/site-root.txt` | index digest for static builds | not served |
| `/nix/store/…-looklab-site/dist` | built SPA from `site/scripts/build-site.sh`, `services.looklab.site.distDir` | public at `/` |
| `/var/lib/looklab-secrets/litestream.env` | Litestream credentials, mode 0600, root-only | never served, never in the store |

Both units set `StateDirectoryMode=0700` and `UMask=0077`; `deploy/run-local.sh` sets `umask 077` before creating its state directory, so new database, blob and secret files are owner-only. Do not chmod an existing project or user directory to enforce this; create a new state root instead.

Every worker publication writes `data/developers/conformance-v1.zip` and its SHA-256 metadata alongside the catalog, from the `data/card/conformance-v1` tree, so the live developer download works without the sample-site generator. A publication fails rather than omitting the download when that source tree is absent.

The module writes `/etc/looklab/looklab.toml` from the options (`bind`, `origin`, `rpId`, `corsOrigins`, `stateDir`, `dataDir`, `manualsDir`, `site.distDir`), seeds `data/` from the flake on first start, and creates `site/data`. `init` runs before the server starts: it creates the missing state directories, generates the server secret once and runs every SQLite migration. A fresh database has no published catalog; the worker's startup publishes one from `data/` even when there are no Looks yet, so the SPA can render an explicit empty state. `/readyz` returns 503 until that first `data/index.json` exists.

The worker receives `--snapshot-dir /var/lib/looklab/community`, the same root as the server's `snapshot_dir`. Schema publication starts from the full authoritative baseline, applies the approved proposal and publishes a new snapshot version; server intake refreshes its snapshot view without a restart. The proposal's publication transition and catalog-publication request commit in one transaction. Worker publication names that version in the site index and publishes body pages even when no Look fit succeeds. Interrupted publication resumes from its recorded version and content hash. A binary switch does not approve new camera mappings or replace the seeded body files.

The seeded data tree is a copy, not a store link: add a camera transform by writing `${dataDir}/transforms/<make>-<model>.yaml` as the `looklab` user, and `rm ${dataDir}/.seeded` re-seeds from the flake on the next start.

Every seed-service start also installs each packaged transform from `packages.<system>.looklab-data` that `${dataDir}/transforms` lacks, so a deploy that ships a new camera transform makes that camera preparable after the server's startup publication. A packaged transform never replaces a same-named host file: changing an installed transform remains an operator step.

The module refreshes `${manualsDir}` from `packages.<system>.looklab-manuals` on every seed-service start, including when `.seeded` exists. Packaged records replace same-named files; files that exist only on the host remain. The refresh does not touch `bodies` or `.seeded`.

Photographic preview scenes are prepared offline; the worker never fetches sources or decodes RAW. `packages.<system>.looklab-scenes` builds the directory: it fetches the six `scene-*.dng` fixtures named in `fixtures/manifest.toml` as fixed-output derivations (URL and SHA-256 from the manifest) and runs the packaged `prepare_scenes` over them. `services.looklab.scenesDir` defaults to that package, so a host publishes the photo scenes without a manual step.

The directory holds one 16-bit PNG per scene plus `index.json`, which records each scene's kind, title, source URL, license, source SHA-256 and PNG SHA-256. The module copies it into `${dataDir}/scenes` on first start, or when `scenes/index.json` is still absent. The worker verifies every PNG against that index and publishes the scenes with their provenance; a digest or size mismatch fails the publication. Without the directory it publishes the three test charts and logs a warning.

To prepare a directory from another manifest or cache, run the same example directly and point `services.looklab.scenesDir` at its output:

```sh
nix develop -c cargo run --locked -p looklab-publish --features photo-scenes --example prepare_scenes -- \
  --manifest fixtures/manifest.toml --cache fixtures/cache --out /var/lib/looklab-scenes
```

For an already seeded host, changing the prepared scene package does not replace the installed directory. In particular, when upgrading from the median-normalized photo scenes to capture-scale scenes ([08 §5](../08-ui.md#5-sample-photos)), stage the new configured source directory alongside `${dataDir}/scenes` and replace the whole directory while publication is stopped, retaining a backup of the previous source directory. Do not mix PNGs and indexes from different preparations. This changes only the preview scene inputs; no Look needs to be refitted.

On a host that already published a catalog, seeding scenes or changing the manual catalog does not by itself trigger a new publication: the worker publishes at startup only when `data/index.json` is missing or the published index has no manuals. Publish once as the service user after the switch:

```sh
sudo -u looklab looklab publish --db /var/lib/looklab/looklab.sqlite3 --blobs /var/lib/looklab/blobs \
  --data /var/lib/looklab/data --manuals /var/lib/looklab/data/manuals \
  --snapshot-dir /var/lib/looklab/community \
  --transforms /var/lib/looklab/data/transforms --out /var/lib/looklab/site
```

Server-side colour fitting uses an installed `data/transforms/<make>-<model>.yaml` first, then a usable A or D65 matrix from the pinned rawler camera database. Browser preparation uses the RAW's local camera matrices and checks settings against the published control schema or the server's draft. The shipped X-S10 and X-T4 files contain DNG ColorMatrix endpoints extracted from licensed or authorized local sources. These are input priors, not native Look measurements or root admissions.

For another camera, `looklab prep --raw <RAW> --jpeg <JPEG> --out <private-directory>` emits a `transform.yaml` from the RAW's DNG profile. Review its body and version, then install that file under the worker's transform directory with the body's filename. Keep the photographs, samples and sensitive seed file private. Scoring fails when a required camera prior is absent; it does not substitute an identity matrix.

Without either transform source, a body stays catalogued and can receive contributions. Its evidence waits for the named input transform while unrelated fits proceed. Target-card downloads remain available when the target and manifested card are publishable.

The server creates the secret with OS randomness when the file is absent and keeps it stable across restarts. Changing it invalidates serial HMACs and every outstanding signed upload, so back it up with the database. Do not place the database, blob store, secret, `data/bodies` source tree or donation fixtures under `site.distDir`; only the worker output belongs at `/data/`.

`origin` must be the exact public page origin and `rp_id` its host or a parent domain; HTTP origins are accepted only for `localhost` and `127.0.0.1`. Nonce responses advertise the configured RP ID, and the SPA uses that value for assertions as well as the server's registration options.

## Worker lanes

The worker claims jobs from one SQLite table. `--lane` splits the claim by job kind so a long fit cannot hold publication:

| Lane | Job kinds |
|---|---|
| `publish` | `publish_site`, `blob_gc` (`hard_delete_blobs`) |
| `fit` | `consistency_score`, `honest_duplicate_merge`, `card_verification`, `nightly_refit`, `revert_refit`, `model_assessment`, `lut_rebase`, `lut_import`, `bounties` |

`--lane all` is the default and keeps the single-process behaviour, including unknown job kinds stored by a newer server. A lane filters candidates in SQL, keeps the queue order, and never reclaims another lane's expired lease. The `publish_site` single-writer guard is unchanged: one publisher writes the site tree at a time.

The module runs `looklab-worker` with `--lane fit` and its refit memory limits, plus `looklab-publisher` from the same package with `--lane publish` and lower limits. Both use the same arguments, run after `looklab-seed-data`, and restart when the packaged data changes. `lut_import` and `lut_rebase` run `import_lut_look`, and `model_assessment` evaluates fitted probes under the fit options, so they stay in the fit lane. `bounties` loads every sample pool for a target and scores it, which is long numerical work, so it also stays in the fit lane. `card_verification` re-scores accepted card images without fitting, but it shares the fit lane with `consistency_score` and refit completion, which enqueue it with `enqueue_if_idle`; keeping it serial with its enqueuers means a run cannot miss a card accepted while it is queued. `honest_duplicate_merge` clears and rewrites duplicate links with separate statements, so it stays serial with the fits that read them.

Fit progress goes to the worker's journal at INFO: `journalctl -u looklab-worker -f`. Each job logs `job claimed` and `job finished` with its id, kind and elapsed seconds; lines inside a job carry `job`, `fit_component`, `family`, `outer`, `component` or `model_error_fold` span fields. A hierarchical fit logs each outer iteration, body block, conditional Look sweep, joint component sweep and certificate, each held-out model-error fold, release gates and persisted family subjects. The lines carry counts, costs, sweep numbers and body and family ids, never contributor ids or sample values. `looklab-ovh` caps the journal at 256 MB in 32 MB files and 14 days.

## Hosts

`nixosConfigurations.looklab-ovh` ([nix/hosts/looklab-ovh.nix](../../nix/hosts/looklab-ovh.nix)) holds the OVH VPS-1 specifics: the disko layout for the single virtio disk (`/dev/vda`, GPT with a 1 MB BIOS boot partition, a 512 MB ESP and ext4 on the rest), a hybrid GRUB install that boots from either BIOS or UEFI, OpenSSH key-only, automatic garbage collection and the module itself:

```nix
services.looklab = {
  enable = true;
  hostname = "looklab.fujimod.com";
  caddy.acmeEmail = null;          # owner supplies the ACME account email
  litestream.enable = false;       # enabled once the replica exists
  worker.memoryMax = "2.5G";
  worker.memoryHigh = "2G";
};
```

`hostname` sets the Caddy site and the default `origin` (`https://${hostname}`) and `rpId`. `users.users.root.openssh.authorizedKeys.keys` currently lists this workstation's public keys; replace the list with the owner's.

The worker has no CLI switch for refit batch size; peak memory tracks the batch a job carries, and `worker.memoryMax` / `worker.memoryHigh` bound it with cgroup limits. `worker.leaseSeconds` and `worker.seed` map to `--lease-seconds` and `--seed`. The VPS-1 has 2 vCPU and 3825 MiB, so the shipped limits are 2.5G max and 2G high: a 1,000-image refit in one batch does not fit, and needs small batches or VPS-2.

A hierarchical fit uses up to `--fit-threads` threads (environment `LOOKLAB_FIT_THREADS`; default the available parallelism, which honours the unit's CPU quota) for concurrent family solves and joint-refinement row evaluation. Each concurrent family holds its own pool and solver working set, so the family stages' peak memory grows with the thread count; the joint refinement buffers at most three 8-row chunks per thread, about 20 MiB at two threads. `LOOKLAB_FIT_THREADS=1` restores the serial memory profile without changing results.

Adding a staging host is a new file plus one entry:

```nix
# nix/hosts/looklab-staging.nix
{ ... }: {
  imports = [ ];
  system.stateVersion = "26.11";
  networking.hostName = "looklab-staging";
  # disko layout for that provider's disk, boot loader, OpenSSH, firewall
  services.looklab = {
    enable = true;
    hostname = "staging.looklab.example";
    caddy.acmeEmail = "ops@example";
  };
}
```

and in `flake.nix`:

```nix
nixosConfigurations.looklab-staging = nixpkgs.lib.nixosSystem {
  system = "x86_64-linux";
  modules = [
    disko.nixosModules.disko
    self.nixosModules.looklab
    ./nix/hosts/looklab-staging.nix
  ];
};
```

Both hosts keep their own state and passkey RP IDs. Credentials are bound to the RP ID, so a staging host needs its own hostname and its own first admin.

## Install from Debian 13

The VPS arrives with Debian 13 and a root SSH login. The install kexecs into a NixOS installer, partitions the disk with the flake's disko layout, copies the system closure and reboots. **It wipes the target disk**, so only run it against the fresh VPS, never against a host that holds data.

```sh
# 1. DNS for the hostname already points at the VPS, or at least the IP is known.
# 2. The workstation can reach root@<ip> with a key.
nix run github:nix-community/nixos-anywhere -- \
  --flake .#looklab-ovh \
  --build-on local \
  --target-host root@<ip> \
  -i ~/.ssh/id_ed25519
```

`--build-on local` builds the closure here and copies it, which needs the looklab packages built once on the workstation. Omit `-i` when the agent already offers the key. To exercise the disk layout in a VM without touching the VPS:

```sh
nix run github:nix-community/nixos-anywhere -- --flake .#looklab-ovh --vm-test
```

After the reboot, `ssh root@<ip>` lands on the new system, and `systemctl status looklab-server looklab-worker looklab-publisher caddy` shows the four units.

## Deploy and roll back

Build and copy from the workstation; the VPS does not need a compiler:

```sh
nixos-rebuild switch --flake .#looklab-ovh \
  --target-host root@<ip>
```

`nixos-rebuild` builds every changed derivation locally, copies the closure over SSH, switches the profile and restarts the units whose definitions changed. The server drains in-flight requests and the worker finishes its current job on `SIGTERM`, so a switch during a job delays the restart by up to the worker's `TimeoutStopSec`.

Roll back a binary switch only after verifying that the older binaries support the applied migrations and stored contribution purposes:

```sh
ssh root@<ip> 'nix-env --rollback -p /nix/var/nix/profiles/system \
  && /nix/var/nix/profiles/system/bin/switch-to-configuration switch'
```

GRUB keeps the previous generations on the ESP; `boot.loader.timeout = 5` gives five seconds at boot to pick an older entry. A rollback restores binaries, the unit files and the generated config, but not the state directory, so a migration that already ran stays applied. Check database migration compatibility before starting an older binary.

Routine deployments do not require a new provider snapshot or a manual SQLite backup. Recovery relies on the automatic daily VPS backups, retained NixOS generations and rebuilding derived data. Restoring a daily snapshot can lose changes since that snapshot; that recovery point is accepted for routine deployments.

SQLx rejects applied migrations absent from the binary. In particular, the pre-0021 server cannot start against a database with migration 0021, and its worker does not exclude deferred monochrome contributions from colour fitting. A listed NixOS generation is not proof that it can safely run against the current database.

For an incompatible rollback, stop the server and both worker units and preserve the current database, backup and server secret. Do not restore an older database over newly accepted contributions or run a downlevel worker against monochrome records. Prefer a forward fix; restore a backup only after establishing that no accepted work is lost.

## Secrets

- **Server secret.** `/var/lib/looklab/server-secret`, mode 0600, created by `looklab-server init` on first start. The daily VPS backup includes it; keep a copy outside the VPS as well, because losing it invalidates serial HMACs and every outstanding signed upload.
- **Litestream credentials.** `/var/lib/looklab-secrets/litestream.env`, mode 0600, owned by root, read by systemd as `EnvironmentFile` and never by a Nix expression:

  ```
  LITESTREAM_ACCESS_KEY_ID=…
  LITESTREAM_SECRET_ACCESS_KEY=…
  ```

  The module creates the directory 0700 and the file's path is `services.looklab.litestream.envFile`; write the file by hand after the install. No secret belongs in the flake, the store or `configuration.nix`.
- **ACME account.** `services.looklab.caddy.acmeEmail` registers the Caddy ACME account; it is an email, not a credential.

## First admin

Registration creates a credential on first use; it has no roles. Grant the first admin offline through the audited CLI actor, which writes the grant and its audit entry in one transaction:

1. Open the site, create a profile with a display handle you control, and complete the passkey prompt.
2. Find the internal credential id when you do not want to match by handle:

```sh
sudo -u looklab sqlite3 'file:/var/lib/looklab/looklab.sqlite3?mode=ro' \
  "SELECT id, display_handle FROM credentials WHERE status='active' ORDER BY created_at DESC LIMIT 5"
```

3. Run the packaged CLI as the service user:

```sh
sudo -u looklab looklab admin grant \
  --db /var/lib/looklab/looklab.sqlite3 \
  --subject <internal-id> \
  --role admin \
  --reason "first admin bootstrap"
```

`services.looklab.cli.package` installs that binary on the host; it opens the database directly, so it runs as `looklab` beside the running server.

`looklab-server bootstrap-admin --config /etc/looklab/looklab.toml (--credential <id> | --display-handle <name>)` is the equivalent path inside the server binary; `--display-handle` is accepted when exactly one active credential carries it and fails on an ambiguous handle. A public handle registered by someone else before bootstrap can be selected by mistake, so prefer `--subject`/`--credential` when more than one person can reach the instance. The grant never goes through an unauthenticated HTTP route.

**Admit a community LUT.** A donated `.cube` becomes an approved `lut_defined` Look through the same audited CLI actor, without a browser session or passkey. The command writes the proposal, its cube bytes, the approval decision, the `moderation_decision` audit row and the `lut_import` job in one transaction; the worker publishes the Look version.

The manifest and its cubes ship in the release's `data/luts` directory, and an already-seeded host does not refresh `/var/lib/looklab/data`, so point `--manifest` at that directory in the release checkout or in the `looklab-data` store path:

```sh
sudo -u looklab looklab admin import-lut \
  --db /var/lib/looklab/looklab.sqlite3 \
  --blobs /var/lib/looklab/blobs \
  --manifest /path/to/data/luts/manifest.toml \
  --id leica-classic-gold-200
```

`--reason` overrides the manifest entry's admission reason. Without `--manifest`, pass `--cube`, `--name`, `--license` or `--own-work`, `--attribution`, `--encoding` and `--reason`, plus the base flags for the declared encoding. The command refuses cube bytes that do not match the manifest `sha256`, a cube over the 16 MiB limit, an empty reason and a manifest entry whose `role` is not `original` without `--allow-non-original`; nothing is stored in those cases.

A display-referred entry whose declared base is not a published Look, whether an intended family rendering or a body rendering with a missing field, publishes a labelled approximate preview on the neutral baseline rather than a matchable target.

**Revert a Look and reject contributions.** The same audited CLI actor restores a published version as a new version, rejects named contributions and queues repair for their families. Each rejected id must belong to the reverted Look's evidence. If calibration used it, numerical calibration repair is due at the next scheduled release. The command reports whether the restored copy is current or a historical copy that needs rebuilding.

```sh
sudo -u looklab looklab admin revert \
  --db /var/lib/looklab/looklab.sqlite3 \
  --blobs /var/lib/looklab/blobs \
  --look <look-slug> \
  --version 3 \
  --reject-contribution <contribution-id> \
  --reason "the contribution mislabels the rendering"
```

**Designate a component's gauge reference.** The audited CLI actor records which body, exposure mode and WB mode fix `ξ = 0` and `ω = 1` for the component containing the body ([02 §2.1](../02-color-pipeline.md#21-exposure-and-wb-gauges)). The exposure mode must be the body schema's default; the WB mode is a key (a schema WB value or a physical WB mode the body's contributions recorded, such as `Custom`), never a class number. The command writes a `gauge_designation` audit row and queues the affected calibration release. The release queues each family's first update under that designation. Each update must pass its own re-anchor gate (root non-regression against the previous version) before it publishes, becomes the Look's anchor and logs a `re_anchor` row naming the designation. A failing family update is held independently.

```sh
sudo -u looklab looklab admin designate-gauge \
  --db /var/lib/looklab/looklab.sqlite3 \
  --bodies /var/lib/looklab/data/bodies \
  --snapshot-dir /var/lib/looklab/community \
  --body fujifilm/x-t4 \
  --exposure-mode dr100 \
  --wb-mode Custom \
  --reason "G1 starts the canonical Look from white-balanced scene colour; Custom WB set from a neutral target is the closest class. AutoAmbiancePriority keeps warm light and has 3 images. Relies on the 17 Custom images having been set from a neutral target."
```

**Re-anchor a realization's firmware reference.** The reference changes by itself only when every contribution at the old reference version has been withdrawn or rejected ([02 §4.2](../02-color-pipeline.md)). A moderator can re-anchor earlier with a reason; the documented rule (most distinct eligible native captures, ties to the lowest version) chooses among the other versions, and the command refuses when no other version has eligible native captures. It writes the history row and a `firmware_reference_change` audit row in one transaction, queues the family update and the realization's fit, prints the new reference and exits.

```sh
sudo -u looklab looklab-worker \
  --db /var/lib/looklab/looklab.sqlite3 \
  --blobs /var/lib/looklab/blobs \
  --reanchor-firmware fujifilm/x-m1@1:provia \
  --reason "the reference firmware's photos were shot with a lens correction profile"
```

**Block future intake.** Blocking stops a profile from proposing, uploading, donating fixtures or confirming from files. It does not change the profile's tier, roles or reputation, and withdrawal still works. A repeated block records nothing new.

```sh
sudo -u looklab looklab admin block-intake \
  --db /var/lib/looklab/looklab.sqlite3 \
  --profile <internal-id> \
  --reason "repeated mislabelled uploads"
```

**Exclude or restore a credential's evidence.** Review the selected profile and possible serial-linked candidates first. Exclusion blocks intake and queues affected fits without changing tier or reputation. Restoration re-enables evidence and queues those subjects again; it does not remove an independent `block-intake` decision. Each serial-linked candidate requires its own decision. Both actions are audited.

```sh
sudo -u looklab looklab admin review-credential-evidence \
  --db /var/lib/looklab/looklab.sqlite3 --profile <internal-id>
sudo -u looklab looklab admin exclude-credential \
  --db /var/lib/looklab/looklab.sqlite3 --profile <internal-id> \
  --reason "suspected fabricated measurements"
sudo -u looklab looklab admin restore-credential \
  --db /var/lib/looklab/looklab.sqlite3 --profile <internal-id> \
  --reason "measurements verified"
```

## Activate deferred monochrome intake

Monochrome intake requires an approved camera schema with monochrome capability and family-scoped controls. Deploying the binaries does not replace the server's authoritative snapshot.

The verified X-T4 proposal payload is the complete `data/bodies/fujifilm-x-t4.yaml` from the deployed release. It covers epoch 1, firmware 1.00 through 1.99. Its SHA-256 is `eb64eeac7f9f76d51438794f6be4de3b150dec17fb7fdf0000ef14c2068ac2fa`.

1. Sign in with the real administrator account at `https://looklab.fujimod.com`.
2. Open `/community/propose?kind=schema_change`, select the advanced payload editor and replace the example with the complete X-T4 YAML. The example is for a different camera.
3. Submit the schema; the signed-in session authorizes it.
4. Open Review and approve that schema proposal with an audit reason, for example: "Enable deferred Acros, Monochrome and Sepia measurements for model development, with explicit consent and 180-day retention. This does not enable a monochrome fitter." The administrator role permits this decision; a seeder grant is not required.
5. Check the proposal's published snapshot and the camera data reached through `/data/index.json`. Confirm that the X-T4 epoch exposes monochrome capability before asking for a resubmission.

Approval publishes the camera catalog independently of fitting. A new monochrome send requires explicit model-development authorization, has a 180-day retention limit, and receives no colour-fitting or scientific credit. Do not reseed the production data directory, edit its authority files directly or substitute a test credential for the administrator.

## Backups and Litestream

Production relies on OVH's automatic daily VPS backup. It snapshots the whole disk, so the state directory (database, blobs, server secret, publication tree) and `/etc` are covered; a restore runs from the OVH control panel onto the same VPS or its replacement. The recovery point is the last daily snapshot, and the restore replaces everything written since then, including Litestream's metadata if that is enabled.

Litestream remains the documented upgrade path when a finer recovery point is needed. It replicates the SQLite database every second to an S3-compatible replica and restores only the database, not blobs, the secret or the published site tree. It is off by default; enable it in the host config once the bucket exists:

```nix
services.looklab.litestream = {
  enable = true;
  url = "s3://looklab-sqlite/looklab";
  region = "eu-central-1";
  endpoint = null;                 # set for an S3-compatible provider
};
```

The module writes `/etc/looklab/litestream.yml` (0.5 schema: `dbs`, `snapshot`, `l0-retention`, `socket`) and runs `litestream replicate` as a fourth unit beside the server and the two worker units. `docs/ops/litestream.md` covers WAL checkpointing with four processes, retention and the drill.

Restore onto the host, with all application units and replication stopped:

```sh
systemctl stop looklab-litestream looklab-worker looklab-publisher looklab-server
cd /var/lib/looklab
mv looklab.sqlite3 looklab.sqlite3.lost
mv looklab.sqlite3-wal looklab.sqlite3-wal.lost 2>/dev/null || true
mv looklab.sqlite3-shm looklab.sqlite3-shm.lost 2>/dev/null || true
sudo -u looklab litestream restore -config /etc/looklab/litestream.yml \
  -integrity-check full -o /var/lib/looklab/looklab.sqlite3 s3://looklab-sqlite/looklab
sudo -u looklab litestream reset -config /etc/looklab/litestream.yml /var/lib/looklab/looklab.sqlite3
systemctl start looklab-server looklab-worker looklab-publisher looklab-litestream
curl -fsS http://127.0.0.1:8080/readyz
```

`litestream reset` drops the metadata for the replaced file so the next sync writes a fresh snapshot instead of continuing the old chain. The replica holds contribution metadata, serial HMACs and WebAuthn credentials; blobs, the server secret and the published site tree are not covered and need their own backups.

### Schema-changing cutovers

A NixOS generation rollback does not restore SQLite or the mutable state directory. Migration 38 renames session/signature fields, revokes existing sessions and clears in-flight sends. A generation-28 binary rejects a database with migration 38 applied.

1. Fence public writes before stopping services. Stop the server, both worker lanes and replication if enabled. Server startup, both worker lanes and administrative commands apply migrations.
2. Preserve a coherent backup of SQLite, blobs, the server secret, community snapshots, data and the publication tree, plus the generated configuration and previous NixOS generation. Keep backups private and outside the state directory.
3. Keep worker and publisher startup fenced during the switch. Their service ordering does not prevent them from starting if server initialization fails.
4. Start the new server behind the write fence. Check schema, database integrity, preserved contribution counts, the secret, artifact hashes and browser behavior before reopening ingress.
5. Verify a schema-compatible fallback before accepting new writes. A pre-migration state restore is usable only while no later writes need preservation.

After accepting post-cutover writes, retain the migrated database and use a schema-compatible fallback or a forward fix. Restoring the old snapshot would discard later contributions, moderation decisions, audit rows and sessions. Do not remove migration rows or edit applied migrations to force older binaries to open the database.

`/readyz` checks database access and index parsing, not database/publication consistency. It does not fence intake. Verify the selected versions and their manifests separately.

## Local runs

For a local production-shaped run without systemd:

```sh
deploy/run-local.sh
```

It stores state under `${XDG_STATE_HOME:-$HOME/.local/state}/looklab`, incrementally builds development binaries and the SPA from captured source generations, serves <http://localhost:8080>, and starts the worker before the server. Override the port with `LOOKLAB_PORT` and the state root with `LOOKLAB_STATE_DIR`. Set `LOOKLAB_DATA_DIR` to launch from another `data/` tree, for example one with prepared scenes under `scenes/`; that tree also supplies the bodies and transforms. Installed production services use the release binaries.

### Administrative native endpoint certification

`looklab-worker --lane fit --once --native-endpoint <endpoint.json>` certifies a saved native component without running its optimizer. This mode claims one ready refit job, leaving unrelated jobs and normally scheduled publication and follow-on jobs queued. Multiple components, pinned realizations and unsupported endpoint states are rejected. Ancillary diagnostic fitting is skipped. Ordinary worker defaults and `--once` draining are unchanged.

Use a coherent SQLite backup in a new private recovery directory, with independent copies of every mutable runtime root (`blobs`, `data`, `community`, `site`). Never point recovery writes at production or the original evidence. Queue a refit only in that copy.

The endpoint JSON has `checkpoint`, `family_clips` and `residual_masks` fields. `checkpoint` is the complete stored `model_fit_attempts.states["family"]` JSON value, decoded from its serialized string, including `state` and mode `inventories`. `family_clips` is an array of `{"target": <FamilyTargetId>, "clip": {"function": "tanh_soft_v1", "k": <terminal clip_k>}}` entries from the matching captured terminal families. `residual_masks` contains one `{"target": <FamilyTargetId>, "lambdas": <StageLambdas>, "residual_free": <boolean array>}` record per checkpoint family, taken from the matching component's captured `last_accepted.json`. Bind captured family ids and lambdas exactly to checkpoint targets; the rebuilt residual domain must match the captured mask. Preserve integer fingerprints exactly; do not process this JSON through JavaScript numbers. Check complete terminal target membership and bitwise saved Look/residual prefixes and lambdas before creating the file. Do not rewrite checkpoint generations, fingerprints, coefficients, masks or convergence flags.

Certification reuses the worker's pool preparation, mode rebinding, admission, artifact persistence and publication scheduling. The core recomputes the joint and body certificates and required held-out model-error fits. A rejected or nonpublishable endpoint never falls back to optimization; existing publication gates still apply.

## Sizing

On a local debug build the server idles near 22 MB RSS and peaked at 174 MB after page loads and uploads; an idle worker uses about 15 MB. Worker memory scales with refit batch size: a synthetic 1,000-image Look refit in one batch reached about 2 GB RSS, so a 1 GB host suits small batches and larger refits need more memory. All units share one SQLite file; run exactly one fit worker and one publisher. The worker polls every 5 s, renews its job lease every third of `--lease-seconds`, and reclaims interrupted jobs after the lease expires. Queued jobs live in SQLite and survive restarts; the startup path re-queues requested publications and publishes a missing catalog.

The fit worker returns a finished job's freed heap to the OS when `LOOKLAB_TRIM_AFTER_JOB=1`, which the module sets for the fit lane. glibc otherwise keeps freed arena blocks: on a one-family real-pool drain whose refit found no eligible images, so it measured the job suite rather than a fit, the process peaked at about 1.95 GB and idled at 2,010 MB RSS without the trim, and at 20 MB with it. `MALLOC_MMAP_THRESHOLD_=131072` alone and `MALLOC_TRIM_THRESHOLD_=131072` alone left 1,042 MB and 1,040 MB idle (setting either freezes both dynamic thresholds); together they left 1,025 MB, and `MALLOC_ARENA_MAX=2` alone left 1,920 MB. Only the trim releases the free pages below live blocks. A non-NixOS deployment can set the same variable on the fit process.

The default worker solve uses the fitter's sweep limit. An explicit `WorkerConfig::sweep_budget` limits total sample evaluations and produces a resumable checkpoint on exhaustion. A fixed 2M-evaluation budget cannot reach final refinement for the 1,000-image fixture after warm-up.

## Browser error diagnostics

For a reported web-app failure, read the private recent reports on the host:

```sh
sudo -u looklab looklab-server client-errors \
  --config /etc/looklab/looklab.toml --limit 50
sudo -u looklab looklab-server client-errors \
  --config /etc/looklab/looklab.toml --limit 100 --json --release <64-lowercase-hex-build-id>
```

The command opens the existing database read-only, without migrations. Default limit is 50, accepted range is 1 to 1000, newest first. Output includes UTC receipt time, build SHA-256, route category, error category/type and application asset locations. For WASM, the displayed line and column are function index and byte offset. No error text is collected: use the location and the matching build to find the failing code. Multiple incidents at one location can be deduplicated within a page; report counts are not visitor counts.

The page's `script[src$="errors.js"]` carries `data-release`, a SHA-256 over the page template and emitted application JS/WASM. Preserve the distribution for a deployed build when investigating it. A rebuild with different emitted bytes has a different identifier; the identifier is not a Git revision or an integrity signature.

Intake is `POST /api/client-errors`, 204 on acceptance, 400 on invalid schema, 408 when the configured `body_timeout_seconds` expires, 413 over 16 KiB, 415 without JSON media type and 429 when its global bucket is exhausted. No public GET exists. Requests carry no session token, cookies or referrer; reports contain no exception messages or console arguments. Do not add request-body, IP or authorization logging to troubleshoot this channel.

The private `client_errors` table holds at most 10,000 reports. Inserts delete rows older than 14 days and enforce the count cap atomically; read-only retrieval filters the same time window. On an idle service, expired rows are physically removed by the next insert, not by the CLI. Backups follow their own expiry policy. Serverless previews disable reporting; split-origin builds use `LOOKLAB_API_BASE` and the configured CORS origins.

Run the browser boundary check without a running application or photo fixtures:

```sh
nix build --no-link nixpkgs#playwright-driver nixpkgs#playwright-driver.browsers
nix develop -c env \
  PLAYWRIGHT_MODULE="$(nix eval --raw nixpkgs#playwright-driver)/index.mjs" \
  PLAYWRIGHT_BROWSERS_PATH="$(nix eval --raw nixpkgs#playwright-driver.browsers)" \
  node site/checks/client-errors.mjs
```

## Readiness and smoke checks

```sh
curl -fsS http://127.0.0.1:8080/healthz
curl -fsS http://127.0.0.1:8080/readyz
curl -fsS http://127.0.0.1:8080/data/site-root.json
curl -fsS http://127.0.0.1:8080/data/index.json | head -c 200
sqlite3 'file:/var/lib/looklab/looklab.sqlite3?mode=ro' \
  "SELECT kind, status, COUNT(*) FROM jobs GROUP BY kind, status"
```

`/readyz` is 200 only when SQLite answers and, if `site.data_dir` is configured, the published index parses with format `looklab-site/1`. A missing index is reported as `site: missing`, an unparsable one as `site: invalid`.

`nix build .#checks.x86_64-linux.looklab-deploy -L` boots the module in a VM, waits for the server and both worker units, checks that the fit unit has `LOOKLAB_TRIM_AFTER_JOB=1`, checks `/healthz`, `/readyz`, `/`, `/data/index.json`, the state-dir and secret permissions, then restarts the units and checks that the secret, the published index and the migrated database survive. It also holds a running fit job with an expired lease and a queued fit job that sorts first, requests a publication through the generation counter, and checks that the publisher rewrites the index while both fit jobs stay untouched. The published index must list the six photo scenes and the three test charts with CC0 provenance, and a scene PNG must match its listed digest.

To prove persistence and publication from the browser: create a profile, sign in, upload one batch, and open Your contributions. Restart both services, then reload `/me`; the contribution must still be listed. The worker log or the `jobs` query must show the queued scoring and publication rows moving to `done`, and `/data/index.json` must keep the same digest unless the catalog changed.

## Containers

Run the server and the two worker units as three processes of the same image, sharing one volume at `/var/lib/looklab`; do not run them in one container with a shared PID namespace. Run one worker with `--lane fit` and one with `--lane publish`, never two on the default `--lane all`; a single `--lane all` process is still valid. Pass the config file or the `LOOKLAB_*` variables, expose only the server port, and send SIGTERM to each process. The server drains in-flight HTTP requests and closes the pool; each worker finishes its current job and exits without claiming another. Do not run the workers on an ephemeral filesystem: SQLite, blobs and `site/data` must be on the persistent volume. `deploy/looklab.toml.example` lists every config key for a hand-written file.

## Untouched constraints

Public intake still requires the legal review tracked in docs/10 Q3. Do not open registration to the public and do not create DNS, accounts or hosting from this repository.
