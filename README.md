# GridForge

**An operator console and event-driven control plane for distributed energy resources.**

GridForge is a Rust system for operating a fleet of batteries, inverters and meters at customer sites. It ingests device telemetry, keeps an ordered and deduplicated history, shows the fleet's current state, and delivers auditable commands and campaigns across the fleet.

> **Status:** GridForge is under active development. This README describes the intended finished system; see tags and releases for current maturity.

## What works today

Done:
- [x] Multi-arch builds, Trivy scan, SBOM, Cosign signing, digest promotion to staging and prod
- [x] Postgres migrations (`events`, `device_state`), expand/contract policy
- [x] `/healthz`, DB-aware `/readyz`, Prometheus `/metrics`
- [x] Local Compose stack: app, processor, Redpanda, Postgres
- [x] 12 database integration tests (migrations + persistence)
- [x] CI gates: fmt, clippy, buf, OpenAPI, kubeconform, proof lint, layering scan
- [x] Protobuf ingest → Kafka → processor → `events` + `device_state`
- [x] HTMX dashboard: events, devices, staleness gauges
- [x] In-cluster proof runs after every deploy, rollback drill, prod-promote tooling

Planned:
- [ ] Delivering commands to devices (transactional outbox + relay, audit trail)
- [ ] Live-updating console views (server-sent events)
- [ ] Controlled fleet-wide command rollouts (campaigns and waves)
- [ ] Distributed tracing and SLO-based alerting (OpenTelemetry)
- [ ] AWS deployment target (EKS, RDS, MSK)

## Quickstart

```bash
git clone https://github.com/iilish/grid-forge.git
cd grid-forge
cp .env.example .env
just up
curl -fsS http://localhost:8080/healthz
curl -fsS http://localhost:8080/readyz
```

Open <http://localhost:8080> for the console. Then run the full local gate (this needs the verification tools below):

```bash
just check-full
```

Stop the stack with `just down`. See [Prerequisites](#prerequisites), [Ports and URLs](#ports-and-urls) and [Configuration](#configuration) for details.

## Prerequisites

Core local development:

| Tool | Tested with | Needed for |
|---|---|---|
| **Rust** | 1.99.0, edition 2024 | Building and testing the workspace. |
| **Docker Engine or Docker Desktop** | 28.3+ with Compose v2 | Postgres, the Kafka-compatible broker and the local stack. |
| **just** | 1.58+ | All project commands. |
| **curl** | Any recent version | Health checks and smoke tests. |

Full verification and cluster workflows:

| Tool | Tested with | Needed for |
|---|---|---|
| **cargo-nextest** | 0.9+ | `just test`. |
| **cargo-deny**, **cargo-audit** | 0.21+, 0.23+ | Dependency checks added to `just lint` when configured. |
| **sqlx-cli** | 0.9+ | Prepared-query checks added to `just lint` once queries exist. |
| **buf** | 1.75+ | Protobuf lint and later breaking-change checks. |
| **yq** | Mike Farah v4.53+ | OpenAPI YAML parse check. |
| **Helm** | 4.3+ | Chart lint and local Kubernetes deployment. Needs the `redpanda` repo (`helm repo add redpanda https://charts.redpanda.com`) for `just redpanda-check`. |
| **kubeconform** | 0.8+ | Kubernetes schema validation for the Helm chart and Postgres manifests. |
| **kubectl** | 1.32+ | Inspecting local clusters and proof jobs. |
| **k3d** | 5.9+ | Local Kubernetes without a separate VM. |
| **cosign**, **trivy**, **syft**, **crane** | 3.1+, 0.76+, 1.57+, 0.22+ | Release signing, scanning, SBOM and digest checks. |
| **Argo CD CLI** | 3.6+ | Debugging sync and application health. |

You need macOS, Linux, or Windows with WSL2. Node and pnpm are **not** required; the UI is server-rendered Rust.

No port conflicts: the stack uses 8080, 5432 and 9092 by default.

## What `just up` starts

`just up`:

1. Checks that Docker is running.
2. Starts Postgres and Redpanda (single-node, Kafka-compatible broker) in containers; a one-shot topic-init job creates the `telemetry.v1` topic (6 partitions).
3. Builds the GridForge image locally.
4. Applies database migrations.
5. Starts the GridForge web and ingest process.
6. Waits until `/readyz` reports ready.

The simulator is **not** started automatically. Run `just simulator` when you want synthetic devices.

**First run:** image pulls and the first Rust build dominate; expect several minutes. Later starts are normally seconds. If startup fails, check `just logs`.

**Data:** Postgres uses a named Docker volume. `just down` stops and removes containers but keeps the data. `just down --volumes` deletes the local database and broker data.

**Healthy first run:**

```bash
curl -fsS http://localhost:8080/healthz   # process is alive
curl -fsS http://localhost:8080/readyz    # dependencies are reachable
curl -fsS http://localhost:8080/metrics   # metrics are exposed
```

The console at <http://localhost:8080> should load. On the first milestone it shows the walking-skeleton dashboard and a test-event form.

## Ports and URLs

| Service | Address | Notes |
|---|---|---|
| **Console and HTTP API** | <http://localhost:8080> | UI, ingest, health and metrics share the listener. |
| **Liveness** | <http://localhost:8080/healthz> | Process health only. |
| **Readiness** | <http://localhost:8080/readyz> | Fails when a required dependency is unavailable. |
| **Metrics** | <http://localhost:8080/metrics> | Prometheus text format. |
| **Postgres** | `localhost:5432` | Database `gridforge`, user `gridforge`, local password only. |
| **Kafka-compatible broker** | `localhost:9092` | Redpanda locally; used from the telemetry milestone onward. |
| **Broker admin API** | `localhost:9644` | Redpanda admin endpoint when enabled. |

There is no separate admin UI. Use `just logs`, the metrics endpoint and the console.

## Configuration

Copy [`.env.example`](.env.example) to `.env`:

```bash
cp .env.example .env
```

`.env` is gitignored. Never reuse these local credentials outside local development.

| Variable | Safe local default | Required when |
|---|---|---|
| `GRIDFORGE_ENV` | `local` | Always; selects environment behavior. |
| `GRIDFORGE_HTTP_ADDR` | `0.0.0.0:8080` | Always; HTTP listener address. |
| `GRIDFORGE_ORG_ID` | `00000000-0000-0000-0000-000000000001` | Always; sentinel org before multi-tenant login. |
| `RUST_LOG` | `info,gridforge=debug` | Always; log filter. |
| `POSTGRES_USER` | `gridforge` | Local Compose only. |
| `POSTGRES_PASSWORD` | `gridforge` | Local Compose only; must be replaced outside local. |
| `POSTGRES_DB` | `gridforge` | Local Compose only. |
| `DATABASE_URL` | `postgres://gridforge:gridforge@localhost:5432/gridforge` | Always; application database connection. |
| `GRIDFORGE_KAFKA_BROKERS` | `localhost:9092` | From the telemetry milestone onward. |
| `GRIDFORGE_SIMULATOR_DEVICES` | `20` | `just simulator`. |
| `GRIDFORGE_SIMULATOR_INTERVAL_MS` | `1000` | `just simulator`. |
| `GRIDFORGE_SIMULATOR_DURATION_SECS` | `0` (run until interrupted) | `just simulator`. |
| `GRIDFORGE_OIDC_ISSUER_URL` | none | When operator login is enabled. |
| `GRIDFORGE_OIDC_CLIENT_ID` | none | When operator login is enabled. |
| `GRIDFORGE_OIDC_CLIENT_SECRET` | none | When operator login is enabled. |

The OIDC values have no safe defaults and must be set manually. Staging and production get secrets from External Secrets or SOPS, never from `.env`.

## Architecture

```mermaid
flowchart LR
  subgraph Edge["Edge / simulation"]
    DEV["Devices and DERs"]
    SIM["Simulator"]
  end

  subgraph CP["GridForge control plane"]
    ING["Ingest API"]
    KAFKA[("Kafka / Redpanda")]
    PROC["Processor"]
    RELAY["Relay"]
    WEB["Web console"]
    DB[("PostgreSQL")]
  end

  IDP["OIDC provider"]
  BROWSER["Operator browser"]
  OBS["Logs, metrics, traces"]

  DEV -->|"telemetry.v1"| ING
  SIM -->|"telemetry.v1"| ING
  ING --> KAFKA
  KAFKA --> PROC
  PROC --> DB
  BROWSER --> WEB
  WEB --> DB
  WEB --> IDP
  RELAY --> DB
  RELAY -->|"commands.v1"| KAFKA
  KAFKA --> DEV
  KAFKA --> SIM
  DEV -->|"command acknowledgement"| ING
  SIM -->|"command acknowledgement"| ING
  ING --> OBS
  PROC --> OBS
  RELAY --> OBS
  WEB --> OBS
```

### Telemetry path

1. A device or simulator posts a versioned Protobuf envelope to the ingest API.
2. Ingest validates the envelope, authenticates the device and publishes it to `telemetry.v1`.
3. The processor writes history idempotently and updates the device's latest state.
4. The console renders the result. Later, SSE pushes live updates.

### Command path

1. An operator submits a command or launches a campaign.
2. The command and an outbox row commit in one Postgres transaction.
3. The relay publishes the command to `commands.v1`.
4. The device executes it and reports an acknowledgement on the telemetry path.
5. The command timeline and audit trail record every transition.

Postgres is the system of record. Kafka is the durable transport between processes, not the source of truth for what an operator sees.

## What it does

- **Fleet visibility.** Latest power, state of charge, voltage, status and last-seen age per device, grouped by site.
- **Durable telemetry.** Partitioned history that survives processor, ingest and database restarts.
- **Correctness under messy data.** Idempotent writes for duplicates, explicit late-data and clock-skew rules, and visible data-quality counters.
- **Device registry.** OIDC login, viewer and operator roles, device lifecycle and audit trails.
- **Commands.** A command state machine with TTL, client idempotency and an auditable timeline from request to acknowledgement.
- **Live operations.** Server-sent events for device state and command timelines, with reconnect and gap detection.
- **Campaigns.** Wave-based fan-out, live progress, automatic pause on failure thresholds, second-operator approval and a real abort.
- **Operability.** Dashboards, traces, SLOs, burn-rate alerts, runbooks, rehearsed rollback and chaos drills.
- **Portable deployment.** The same release runs on a local cluster, on Kubernetes, and later on AWS.

## Reliability and safety properties

- **At-least-once delivery with idempotent effects.** Duplicates are expected on the wire and deduplicated at the database. Consumers commit offsets only after the durable write.
- **No dual writes.** State changes and their outbox rows commit together.
- **No silent data loss.** Unknown schema versions are parked and counted. Dropped events, late data and clock skew are visible.
- **Build once, promote the same bytes.** Images are built once, signed, scanned and deployed by digest.
- **Schema evolution is safe.** Migrations are forward-only expand, migrate, contract. Version N of the app runs against schema N and N+1.
- **Rollback is rehearsed.** Every gate proves a rollback to the previous digest and records the time.
- **Tenancy is explicit.** Every table carries `org_id`, every repository call takes an org scope, and the database enforces isolation.
- **Proofs are the definition of done.** Every acceptance check and silent-failure detection has a stable ID and a runnable check.

## How to use GridForge

### As an operator

1. Sign in with your organization's OIDC provider.
2. Browse devices by site and inspect latest state and history.
3. Send a command and follow it from Pending to Applied, Rejected or Expired.
4. Launch a campaign in waves, watch progress and abort if the failure threshold is crossed.
5. Review the audit trail for every change.

Operators do not need shell access to the cluster.

### As a developer

Start with the Quickstart. The commands below are the stable developer interface. Commands are introduced by the milestone that needs them; once documented here, their names do not change without a deprecation note.

The release pipeline (`.github/workflows/release.yml`) builds and signs both images for `linux/amd64` and `linux/arm64`, scans them with Trivy, generates SBOMs, and promotes to staging by digest without rebuilding. Values-only changes reach the `deploy` branch with `gh workflow run staging-sync.yml --ref main`; prod tuning is a normal PR plus `just argocd-sync gridforge-prod`. Details are in the folded reference below.

<details>
<summary>Full developer command reference</summary>

#### `just up`

Starts Postgres, applies migrations and starts GridForge. The Kafka-compatible broker is added with the telemetry milestone. Requires Docker. Creates a named data volume. It does not start the simulator. Success: `/healthz` and `/readyz` return 200 and the console loads. Inspect startup with `just logs`.

#### `just down`

Stops and removes local containers. Keeps Postgres and broker volumes. Use `just down --volumes` to delete local data as well.

#### `just logs`

Follows logs from the local stack. `just logs` follows everything; `just logs postgres` follows one service.

#### `just port-forward`

Forwards a local port to the GridForge Kubernetes service. `just port-forward` maps `8080:8080`; `just port-forward 8090` maps local `8090` to the service's `8080`. It uses the current kubectl namespace unless `NAMESPACE` is set, and the service name defaults to `gridforge`; override with `RELEASE`. Requires a running cluster and deployment.

#### `just cluster-up`

Creates the local k3d cluster used for staging. Requires Docker and k3d. k3d merges kubeconfig and sets the current context to `k3d-gridforge`. The cluster survives Docker restarts while its containers exist.

#### `just cluster-stop`

Stops the local k3d cluster without deleting it. Preserves namespaces, Argo CD, secrets, Postgres PVC data, and imported images.

#### `just cluster-start`

Starts the stopped local k3d cluster. Use this after `just cluster-stop`, not `just cluster-up`.

#### `just cluster-down`

Deletes the local k3d cluster and its volumes. This removes Argo CD, namespaces, secrets, and Postgres data. Use only for a clean-slate rebuild.

#### `just argocd-install`

Installs Argo CD `v3.6.3` into the `argocd` namespace and waits for the server rollout. Run after `just cluster-up`.

#### `just argocd-bootstrap`

Creates the `staging` and `prod` namespaces, applies the cluster-scoped Postgres StorageClass once, and applies `deploy/argocd/root.yaml`. Create the namespaces first, then the `gridforge-db` and `gridforge-proof-token` Secrets in both namespaces, before running it; the recipe repeats namespace creation safely. See [`ops/runbooks/staging-lifecycle.md`](ops/runbooks/staging-lifecycle.md).

#### `just argocd-login`

Starts a background Argo CD port-forward and logs the `argocd` CLI in with the initial admin password. Default is `localhost:8090`, which avoids the app port-forward on `8080`. Because it logs in to a real address, `argocd app list` and the other `just argocd-*` recipes work without `--port-forward` flags. To use `8080`, run `just argocd-login 8080` and pass the same port to `just argocd-sync <app> 8080`; stop the Argo forward before `just port-forward 8080`.

#### `just argocd-port-forward`

Forwards the Argo CD UI/API in the foreground. `just argocd-port-forward` maps local `8080` to Argo CD; `just argocd-port-forward 8090` maps local `8090`. Open `https://localhost:<port>`. Stop with `Ctrl-C`.

#### `just argocd-port-forward-bg`

Starts the Argo CD UI/API in the background. `just argocd-port-forward-bg 8090` writes the log to `/tmp/gridforge-argocd-port-forward-8090.log`. Stop it with `just argocd-port-forward-stop 8090`. `just argocd-login` uses this recipe.

#### `just argocd-sync`

Syncs one Argo CD Application through the local port-forward. Run `just argocd-login` once with the same port first. The optional second argument is the local Argo port (default `8090`): `just argocd-sync gridforge-prod 8080`.

#### `just proof-rerun`

Syncs `gridforge-staging`, which re-runs the PostSync proof Job and posts the `prove/staging` GitHub commit status. Run `just argocd-login` once with the same port first.

#### `just phase-gate`

Syncs `gridforge-phase-gate`, which runs the phase-gate Job after prod promotion and posts the `prove/phase-gate` GitHub commit status. Run it after prod is synced and `prove/prod` is green. The phase-gate set is `P0-A4`, `P0-A5`, `P0-A6` and `P0-R1`; R1 stays pending until the rollback drill writes evidence.

#### `just prod-promote [--dry-run]`

Creates the prod promotion PR from the current green staging digest. It reads the staging values from `origin/deploy`, requires `prove/staging` to be green for that build SHA, and no-ops when prod already runs the same image. The PR changes only prod values and is titled `chore: promote <sha> to prod [skip ci]`, so merging it does not rebuild the image. `--dry-run` prints the plan only. It needs `git` push access and an authenticated `gh`.

#### `just prod-sync [--dry-run] [--timeout <secs>]`

Syncs `gridforge-prod` through Argo CD after the promotion PR is merged, waits for health and sync, then polls the `prove/prod` commit status for the prod build SHA. It exits non-zero on proof failure or timeout. The default timeout is 600 seconds. Run `just argocd-login` first. `--dry-run` prints the prod values and the current `prove/prod` status only.

#### `just drill-rollback <second-digest>`

Runs the operator-side rollback drill. It switches staging to the second app digest, waits for Argo to sync and become healthy, restores the original digest, waits again, and commits `prove/evidence/rollback.json` to `deploy`. Pass `--build-sha <sha>` when the second image has no `org.opencontainers.image.revision` label. The drill needs git push access to `deploy`, `crane`, `yq`, and kubectl. Re-run `just phase-gate` afterwards to record `P0-R1`.

#### `just drill-digests`

Lists the most recent distinct staging image digests recorded on the `deploy` branch (newest first, with their build SHAs), so you can pick a `drill-rollback` target without browsing closed promotion PRs. Read-only on any branch: it only fetches `origin/deploy` and reads git history, never touching your working tree. Alternatively `just drill-rollback --previous` skips the picking and drills back to the newest distinct digest automatically.

#### `just build`

Builds every workspace member with `cargo build --workspace`. Runs build scripts, including Protobuf code generation for `gridforge-contracts`. Success: exit code 0 and `target/debug/` contains the generated code and binaries. It does not run tests.

#### `just check`

Runs the fast local gate: `just lint` followed by `just test`. Use it while iterating. It needs no Docker or Postgres and does not modify files.

#### `just check-full`

Runs the full pre-PR and CI gate: `just check` followed by `just test-db`. Use it before opening or updating a pull request and before a release. It starts a disposable Postgres container, runs the database migration tests, and removes the container. It does not touch local stack data.

Success: exit code 0 with every static check, unit/contract test and database test passing. GitHub Actions runs this same command on pull requests, `main` and release tags.

#### `just test`

Runs unit and contract tests with nextest. Database-backed migration and persistence tests are separate in `just test-db`, so `just test` stays fast and does not need Postgres.

```bash
cargo nextest run -p contracts
cargo nextest run envelope
```

Success: exit code 0. Tests never modify your development data.

#### `just test-db`

Starts a disposable Postgres container, exports `DATABASE_URL`, runs the SQLx migration and walking-skeleton persistence tests, and removes the container. Requires Docker. It does not touch local stack data.

```bash
just test-db
```

Success: six database tests pass: four migration tests (fresh schema, idempotent second run, `org_id uuid not null`, down migration removing `events`) and two persistence tests (one inserted event, newest 20 ordering).

#### `just lint`

Runs static checks without modifying files:

- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `buf lint` and `buf format --diff --exit-code`
- OpenAPI YAML parse with `yq`
- `helm lint` and `kubeconform` for the chart (`just helm-check`)
- `kubeconform` for the Postgres manifest (`just postgres-check`)
- `kubeconform` for the Argo CD Applications (`just argocd-check`)
- `kubeconform` for the phase-gate Job and RBAC (`just phase-gate-check`)
- `helm lint` and `kubeconform` for the Redpanda staging values (`just redpanda-check`; requires `helm repo add redpanda https://charts.redpanda.com`)
- `kubeconform` for the Redpanda topic Job (`just redpanda-check`)
- `just prove-lint`
- `cargo xtask check-layering` (fails on violations)

Dependency audits, SQLx prepared-query checks and proto breaking checks are added when those artifacts exist. Success: exit code 0. Fix formatting with `cargo fmt --all`; fix contract or manifest errors at the source. The full lint set needs the tools listed under [Prerequisites](#prerequisites).

#### `just helm-check`

Lints the GridForge Helm chart with the staging and prod values, then renders each release and validates it against the Kubernetes 1.32 schema with kubeconform. It does not install anything into a cluster. Success: both `helm lint` runs and both kubeconform runs print summaries with no invalid resources.

#### `just postgres-check`

Renders `deploy/postgres` with Kustomize and validates the StatefulSet, Service and cluster-scoped Retain StorageClass against the Kubernetes 1.32 schema. It does not install anything into a cluster. See `deploy/postgres/README.md` for the out-of-band secret and apply commands.

#### `just argocd-check`

Renders `deploy/argocd/apps` with Kustomize and validates the Argo CD Application manifests. The Application CRD schema is skipped because it is not part of the Kubernetes core schemas. It does not install anything into a cluster.

#### `just phase-gate-check`

Renders `deploy/phase-gate` with Kustomize and validates the phase-gate Job, ServiceAccount and RBAC against the Kubernetes 1.32 schema. It does not install anything into a cluster.

#### `just redpanda-check`

Validates the Redpanda staging and prod deployments without a cluster. It extracts the inline broker values from `deploy/argocd/apps/redpanda-staging.yaml` and `redpanda-prod.yaml` (each Application pulls the `redpanda` chart from `https://charts.redpanda.com`, so its values live inside the Application manifest), renders the chart with `helm template`, and validates the output against the Kubernetes 1.32 schema. It also renders `deploy/redpanda` and `deploy/redpanda-prod` with Kustomize and validates the topic Jobs that create `telemetry.v1` (6 partitions) against each environment's broker. Run `helm repo add redpanda https://charts.redpanda.com` once first; CI does this in its own step.

#### Release workflow

`.github/workflows/release.yml` runs on a merge to `main`, or manually with `workflow_dispatch`.

To test workflow changes before merging, push the branch and run `gh workflow run release.yml --ref <branch>`. Build, scan, sign, attest, and verify run against that ref; `promote-staging` only runs on `main`.

To verify an existing image without rebuilding, dispatch with `verify_image` and optionally `verify_identity_ref` (default `refs/heads/main`):

```bash
gh workflow run release.yml --ref main \
  -f verify_image=ghcr.io/iilish/grid-forge@sha256:<digest> \
  -f verify_identity_ref=refs/heads/main
```

The `verify-existing` job checks the index signature and the per-platform SBOM and vulnerability attestations, then exits. It skips build and promotion.

It builds the app and proof images for `linux/amd64` and `linux/arm64`, pushes them to GHCR by commit SHA, scans both platforms with Trivy, generates per-platform SBOMs, signs keyless with Cosign, and attests the SBOM and vulnerability results. The Trivy gate fails on fixable HIGH or CRITICAL findings; unfixed base-image findings are recorded but do not block. The proof image keeps a time-bound `deploy/proof/.trivyignore.yaml` exception for its stable kubectl binary. On `main` only, it mirrors the chart and complete staging values to the `deploy` branch, then writes the app and proof tags and manifest digests there. It never rebuilds an image for promotion.

The proof image contains `gridforge-prove`, `gridforge-simulator`, `prove/registry.tsv` and the environment files. The staging app release runs it as a PostSync Job (phase 0 and 1 checks) and posts the `prove/staging` commit status. The separate phase-gate Application runs `P0-A4`, `P0-A5`, `P0-A6` and `P0-R1` after prod promotion and posts `prove/phase-gate`.

#### Staging values sync

Values-only changes (for example tuning `processor.backoffBase/backoffMax`) must reach the `deploy` branch without rebuilding images. Merge the values PR with `[skip ci]` in the title, then dispatch:

```bash
gh workflow run staging-sync.yml --ref main
```

`staging-sync` copies the Helm chart and staging values from `main` to `deploy`, preserves the existing app, proof and build SHA digests, and commits. Argo CD auto-syncs `deploy`, which rolls the affected pods (an env-only change rolls just the processor). It performs no build, scan or signing. Prod values live on `main` and prod syncs manually, so prod tuning is a normal PR plus `just argocd-sync gridforge-prod`.

After the first publish, make both GHCR packages public: `grid-forge` and `grid-forge-proof`. Before that, cluster pulls need an image pull secret.

#### `just simulator`

Creates `GRIDFORGE_SIMULATOR_DEVICES` synthetic devices, sends telemetry every `GRIDFORGE_SIMULATOR_INTERVAL_MS`, listens for commands and acknowledges them. Duration `0` runs until interrupted. Stop with Ctrl-C. It writes to the local database; use `just down --volumes` to reset local data.

#### `just prove 0 local`

Runs the proof suite for gate 0 against the local stack. Gate 0 is the walking skeleton: a test event travels through ingest and Postgres and appears on the dashboard; health, readiness, dropped-event detection and rollback evidence are checked.

Proof gates are numbered delivery milestones, not public API versions. The runner calls them "phases" in its output; the public contract is the check registry.

A run writes `prove/results/<timestamp>-local-p0.tsv`. Success: exit code 0 with every selected check `PASS`. `PENDING` exits 2; only local development may pass `--allow-pending`. Deploy gates never allow it.

To run a gate against a cluster environment (`just prove 1 staging`), set `BASE_URL` to a port-forward of the cluster app: see [`prove/env/staging.env`](prove/env/staging.env) and the *Prove from the laptop* section in [`ops/runbooks/staging-lifecycle.md`](ops/runbooks/staging-lifecycle.md). The runner refuses to run without `BASE_URL` and aborts when `BASE_URL` serves a different build than the cluster deployment.

#### `just prove-list`

Prints every registered check from [`prove/registry.tsv`](prove/registry.tsv) with its ID, gate, kind, function name and description. To add a proof, add a registry row and a `pN_<what_the_check_proves>` function in `crates/prove/src/checks/pN.rs`; see [`crates/prove/README.md`](crates/prove/README.md).

#### `just prove-lint`

Checks that the registry and check implementations agree: duplicate IDs, implementations that are not registered, and, when the local planning documents are present, IDs that appear in one place but not the other. Success: a `lint ok` line and exit code 0. Fix by adding the missing registry row, renaming or removing the stray implementation, or syncing the planning document.

</details>

## Deployment model

| Environment | Runtime | Purpose |
|---|---|---|
| **local** | Docker Compose plus k3d | Inner loop. |
| **preview** | Ephemeral kind cluster in CI | Per-pull-request end-to-end proof. |
| **staging** | Single-node k3s | Automatic deployment from `main`; full proof suite. |
| **prod** | Same chart, promoted digest | Deliberate promotion; safe production proofs. |
| **AWS** | EKS, RDS and MSK or Redpanda | Portability proof and production-shaped runtime. |

A Helm chart packages the services, Argo CD runs in-cluster and syncs from the public repository, and environment values pin the image by digest. Hosted CI never reaches into the cluster; in-cluster proof jobs report their results back to GitHub.

## How it is built

- **Rust workspace.** Shared contracts and domain rules, with separate crates for ingest, processor, relay, web and the simulator.
- **Axum and Tower.** Server-rendered HTML with Askama, HTMX for partial refresh and server-sent events for live operations.
- **Postgres.** SeaORM for entities and ordinary CRUD; SQLx for migrations and hot paths where explicit SQL is clearer or measurably faster.
- **Kafka-compatible transport.** Redpanda locally; the contract is versioned Protobuf topics.
- **Kubernetes.** One Helm chart, Argo CD, digest-based promotion and signed images.
- **Proof runner.** Rust checks with stable IDs, recorded results and a registry that must match the implementations.

## Repository layout

```
crates/{contracts,domain,store,ingest,processor,relay,web,simulator,bench,xtask,prove}
crates/simulator               gridforge-simulator Envelope v1 load generator
deploy/helm/gridforge          one chart, per-service values
deploy/postgres                Postgres StatefulSet, Service and Retain StorageClass
deploy/phase-gate              phase-gate Job, ServiceAccount and RBAC
deploy/redpanda                Redpanda topic Job, staging (telemetry.v1)
deploy/redpanda-prod           Redpanda topic Job, prod (telemetry.v1)
deploy/argocd/apps             Argo CD Applications
deploy/envs/{staging,prod}     environment values and image digests
deploy/proof                   proof image with kubectl, cosign and crane
infra/                         OpenTofu, from the AWS milestone
ops/runbooks/                  one runbook per alert and drill
bench/results/                 committed raw benchmark output
prove/                         registry, environments, results
scripts/                       disposable test infrastructure
.github/workflows/             CI gates
Dockerfile                     release image build
compose.yaml                   local stack: Postgres, Redpanda, migrations, app
justfile
```

## Non-goals

GridForge is not a safety-certified real-time control system, device firmware, a general-purpose IoT platform, a multi-region active-active system, or a microservice showcase. It is a focused operator console and control plane for DER fleets.
