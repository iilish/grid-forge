# Staging lifecycle on k3d

Phase 0 staging runs on a local k3d cluster with Argo CD. The cluster uses the
local Docker daemon and survives Docker restarts while the k3d containers
exist; it does not survive deleting the cluster.

## Choose the loop

- Local app loop: `just up` builds the local Dockerfile and runs Docker Compose.
  Use this for uncommitted code.
- GitOps staging loop: this runbook. Argo CD deploys pushed `main` and `deploy`
  refs; uncommitted local changes are not deployed.

## Prerequisites

- Docker
- k3d
- kubectl
- helm
- argocd CLI, for `just argocd-sync` and `just proof-rerun`
- openssl
- a GitHub fine-grained token for proof commit statuses with:
  - Actions: read
  - Commit statuses: write
  - Contents: read

Fine-grained tokens cannot call the Checks API. True GitHub check runs would need a GitHub App installation token; the proof runner posts commit statuses instead.

This runbook assumes the full Argo CD install. The core-only install omits the
API server and UI, which breaks `just argocd-sync` and `just proof-rerun`.

## Create the cluster

```bash
just cluster-up
```

`k3d cluster create` merges kubeconfig and sets the current context to
`k3d-gridforge`. No manual `kubectl` configuration is needed.

```bash
kubectl config current-context
# k3d-gridforge
```

`k3d cluster stop/start` keeps the context. `just cluster-down` removes it.

## Install Argo CD and log in

```bash
just argocd-install
just argocd-login
```

`just argocd-login` starts a background Argo CD port-forward on `8090` and
stores the CLI session. Because it logs in to a real address, `argocd app list`
and the `just argocd-*` recipes work without `--port-forward` flags.

`8090` avoids `8080`, which `just port-forward` uses for the staging app. If you
prefer `8080`, run `just argocd-login 8080` and pass `8080` to
`just argocd-sync`/`just proof-rerun`; stop the Argo port-forward before
`just port-forward 8080`.

If you need the initial admin password for the UI, read it with:

```bash
kubectl -n argocd get secret argocd-initial-admin-secret \
  -o jsonpath='{.data.password}' | base64 -d
```

## Create namespaces and secrets

Create the namespaces first so the Secrets can be created. `just
argocd-bootstrap` also creates them, but the Secrets must exist before the root
app syncs.

```bash
kubectl create namespace staging
kubectl create namespace prod
```

Create the database secret in each namespace. Use the same password in
`postgres-password` and in the password part of `database-url`.

```bash
DB_PASSWORD="$(openssl rand -hex 32)"
for ns in staging prod; do
  kubectl -n "$ns" create secret generic gridforge-db \
    --from-literal=postgres-password="$DB_PASSWORD" \
    --from-literal=database-url="postgres://gridforge:${DB_PASSWORD}@postgres:5432/gridforge"
done
```

Create the proof token secret in each namespace. The proof Job reads key
`token`.

```bash
export GH_TOKEN="<github-fine-grained-token>"
for ns in staging prod; do
  kubectl -n "$ns" create secret generic gridforge-proof-token \
    --from-literal=token="$GH_TOKEN"
done
```

If the GHCR packages are private, also create an image pull secret and add it to
`imagePullSecrets` in the environment values.

## Bootstrap Argo CD applications

```bash
just argocd-bootstrap
```

This creates the `staging` and `prod` namespaces if needed, applies the
cluster-scoped Postgres StorageClass once, and applies the root app-of-apps.
Argo CD then creates the Postgres, application, Redpanda and topic Applications.

The staging application auto-syncs the chart and values from `deploy`. The
release workflow mirrors the chart and complete staging values there. The prod
application syncs the chart and values from `main` manually.

## Redpanda broker and topics

The broker Application (`gridforge-redpanda-staging`, sync wave 0) installs the
`redpanda` Helm chart from `https://charts.redpanda.com` into `staging`, one
replica with values inline in the Application manifest. The topic Application
(`gridforge-redpanda-topics-staging`, sync wave 1) runs the Job from
`deploy/redpanda` that creates or updates `telemetry.v1` (6 partitions).

Check the broker and topic:

```bash
kubectl -n staging get statefulset,svc redpanda
kubectl -n staging logs job/redpanda-topic-init
kubectl -n staging exec redpanda-0 -- \
  rpk topic describe telemetry.v1 \
  --brokers redpanda-0.redpanda.staging.svc:9093
```

## Access the services

Argo CD UI:

```bash
just argocd-port-forward-bg 8090
```

Then open `https://localhost:8090`. Stop it with:

```bash
just argocd-port-forward-stop 8090
```

GridForge staging:

```bash
RELEASE=gridforge-staging NAMESPACE=staging just port-forward 8080
```

Then open `http://localhost:8080/`.

## Verify staging

```bash
kubectl -n argocd get applications
kubectl -n staging get pods,jobs
kubectl -n staging logs job/gridforge-staging-proof
```

Commit statuses appear in GitHub as `prove/staging` on the build SHA.

The proof Job is kept for 600 seconds after it finishes. If it is gone, run
`just proof-rerun` to recreate it.


## Prove from the laptop

Prove staging only against the staging app pod, never against the local compose
stack:

```bash
kubectl -n staging get pods -l app.kubernetes.io/component=app -o jsonpath='{.items[0].metadata.name}'
kubectl -n staging port-forward pod/<app-pod> 18080:8080
export BASE_URL=http://localhost:18080
just prove 1 staging
```

Port 8080 is usually the local compose stack, so it is not a valid staging
target. The runner prints a target banner (page build SHA vs cluster build SHA)
and aborts when they differ; use `PROVE_SKIP_TARGET_CHECK=1` only during a
rollover. Do not run laptop proofs while a release or PostSync proof is
running.

Cluster-only Job runs (the phase-gate Job checks A4/A5/A6/R1) make no HTTP
calls; they may omit `BASE_URL`. A check that needs HTTP fails with a clear
message when `BASE_URL` is unset, so a missing value never goes unnoticed.

## Re-run proofs

```bash
just proof-rerun
```

This triggers an Argo CD sync, which re-runs the PostSync proof Job.

## Promote staging to prod

After staging is healthy and `prove/staging` is green:

```bash
just prod-promote
```

This creates the prod promotion PR. Review and merge it; its title contains
`[skip ci]` so no image is rebuilt. Then deploy prod:

```bash
just prod-sync
```

`prod-sync` syncs `gridforge-prod` through Argo CD, waits for health and sync,
and polls `prove/prod`. Both commands support `--dry-run`. Run
`just argocd-login` before `prod-sync`.

## Run the phase gate

Run the phase gate after prod is synced and `prove/prod` is green:

```bash
just phase-gate
```

This syncs `gridforge-phase-gate`, which runs `P0-A4`, `P0-A5`, `P0-A6` and
`P0-R1` and posts the `prove/phase-gate` commit status. Before the rollback
drill, `P0-R1` stays pending, which is expected. The Job is deleted after 600
seconds; inspect it with:

```bash
kubectl -n staging get jobs
kubectl -n staging logs job/gridforge-phase-gate
```

## Rollback drill

The drill needs a second app digest that is already built and signed. It does
not need a new merge:

```bash
just drill-rollback sha256:<second-digest>
```

The drill switches staging to the second digest, waits for Argo to sync and
become healthy, restores the original digest, waits again, and commits
`prove/evidence/rollback.json` to `deploy`. Pass `--build-sha <sha>` if the
image has no `org.opencontainers.image.revision` label.

The drill needs git push access to `deploy`, plus `crane` and `yq`. After it
finishes, re-run `just phase-gate` so `P0-R1` verifies the evidence and records
`rollback_s`.

## Stop and start

```bash
just cluster-stop
just cluster-start
```

Argo CD resumes syncing after the cluster starts. The Postgres PVC is retained.
`kubectl` commands fail while the cluster is stopped. Use `just cluster-start`,
not `just cluster-up`, after a stop.

## Delete

```bash
just cluster-down
```

This removes the cluster and its local volumes. The retained-PVC policy only
protects volumes while the cluster exists.
