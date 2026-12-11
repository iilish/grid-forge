set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

# Build every workspace member
build:
    cargo build --workspace

# Start the local stack: Postgres, migrations and GridForge
up:
    docker compose up -d --build --wait --wait-timeout 180

# Stop the local stack; keeps volumes. Use: just down --volumes
down *flags:
    docker compose down {{flags}}

# Follow local stack logs; optionally one service: just logs gridforge
logs *service:
    docker compose logs -f {{service}}

# Forward a local port to the GridForge Kubernetes service
# Use: just port-forward 8090
port-forward local_port="8080" target_port="8080":
    kubectl ${NAMESPACE:+-n "$NAMESPACE"} port-forward "svc/${RELEASE:-gridforge}" "{{local_port}}:{{target_port}}"

# Create the local k3d cluster used for staging
cluster-up:
    k3d cluster create gridforge --servers 1 --agents 1 --wait

# Delete the local k3d cluster
cluster-down:
    k3d cluster delete gridforge

# Stop the local k3d cluster without deleting it
cluster-stop:
    k3d cluster stop gridforge

# Start the stopped local k3d cluster
cluster-start:
    k3d cluster start gridforge

# Install Argo CD into the k3d cluster
argocd-install:
    kubectl create namespace argocd --dry-run=client -o yaml | kubectl apply -f -
    kubectl apply --server-side --force-conflicts -n argocd -f https://raw.githubusercontent.com/argoproj/argo-cd/v3.6.3/manifests/install.yaml
    kubectl -n argocd rollout status deployment/argocd-server --timeout=300s

# Create namespaces, the Postgres StorageClass and the root app-of-apps.
# Create the gridforge-db and gridforge-proof-token Secrets first.
argocd-bootstrap:
    kubectl create namespace staging --dry-run=client -o yaml | kubectl apply -f -
    kubectl create namespace prod --dry-run=client -o yaml | kubectl apply -f -
    kubectl apply -f deploy/postgres/storageclass.yaml
    kubectl apply -f deploy/argocd/root.yaml

# Forward the Argo CD UI/API
argocd-port-forward local_port="8080":
    kubectl -n argocd port-forward svc/argocd-server "{{local_port}}:443"

# Forward the Argo CD UI/API in the background
argocd-port-forward-bg local_port="8090":
    #!/usr/bin/env sh
    set -eu
    pidfile="/tmp/gridforge-argocd-port-forward-{{local_port}}.pid"
    logfile="/tmp/gridforge-argocd-port-forward-{{local_port}}.log"
    if [ -f "$pidfile" ] && kill -0 "$(cat "$pidfile")" 2>/dev/null; then
        echo "Argo CD port-forward already running on localhost:{{local_port}}"
        exit 0
    fi
    rm -f "$pidfile"
    nohup kubectl -n argocd port-forward svc/argocd-server "{{local_port}}:443" </dev/null >"$logfile" 2>&1 &
    pid=$!
    echo "$pid" >"$pidfile"
    sleep 1
    if kill -0 "$pid" 2>/dev/null; then
        echo "Argo CD: https://localhost:{{local_port}} (log: $logfile)"
    else
        echo "failed to start; see $logfile" >&2
        rm -f "$pidfile"
        exit 1
    fi

# Log in to Argo CD through a background port-forward.
# Default 8090 avoids the app port-forward on 8080.
argocd-login port="8090":
    #!/usr/bin/env sh
    set -eu
    just argocd-port-forward-bg {{port}}
    password="$(kubectl -n argocd get secret argocd-initial-admin-secret -o jsonpath='{.data.password}' | base64 -d)"
    argocd login "localhost:{{port}}" --username admin --password "$password" --grpc-web --insecure

# Stop the background Argo CD port-forward
argocd-port-forward-stop local_port="8090":
    #!/usr/bin/env sh
    set -eu
    pidfile="/tmp/gridforge-argocd-port-forward-{{local_port}}.pid"
    logfile="/tmp/gridforge-argocd-port-forward-{{local_port}}.log"
    pid="$(cat "$pidfile" 2>/dev/null || true)"
    if [ -n "$pid" ]; then
        kill "$pid" 2>/dev/null || true
    fi
    pkill -f "port-forward svc/argocd-server {{local_port}}:443" 2>/dev/null || true
    rm -f "$pidfile" "$logfile"
    echo "stopped Argo CD port-forward on localhost:{{local_port}}"

# Sync an Argo CD application through the local port-forward.
# Run `just argocd-login [port]` once with the same port first.
argocd-sync app port="8090":
    just argocd-port-forward-bg {{port}}
    argocd app sync {{app}} --grpc-web

# Re-run the staging PostSync proof Job via Argo CD
proof-rerun port="8090":
    just argocd-port-forward-bg {{port}}
    argocd app sync gridforge-staging --grpc-web

# Run the phase-gate checks via Argo CD
phase-gate port="8090":
    just argocd-port-forward-bg {{port}}
    argocd app sync gridforge-phase-gate --grpc-web

# Deploy a second image, roll back to the current one, and record evidence.
# Pass --build-sha when the image has no org.opencontainers.image.revision label.
drill-rollback digest *flags:
    cargo run -p gridforge-xtask --quiet -- drill-rollback {{digest}} {{flags}}

# List recent staging image digests usable as drill-rollback targets
drill-digests:
    cargo run -p gridforge-xtask --quiet -- drill-digests

# Create the prod promotion PR from the current green staging digest
prod-promote *flags:
    cargo run -p gridforge-xtask --quiet -- prod-promote {{flags}}

# Sync prod after the promotion PR is merged and wait for prove/prod
prod-sync *flags:
    cargo run -p gridforge-xtask --quiet -- prod-sync {{flags}}

# Fast local gate: static checks plus unit and contract tests; no Docker
check: lint test

# Full pre-PR and CI gate: fast gate plus disposable Postgres tests
check-full: check test-db

# Static checks; does not run tests
lint: fmt-check clippy-check contracts-check openapi-check helm-check postgres-check argocd-check phase-gate-check redpanda-check prove-lint layering-check

# Check formatting without changing files
fmt-check:
    cargo fmt --all --check

# Clippy with warnings denied
clippy-check:
    cargo clippy --workspace --all-targets -- -D warnings

# Protobuf lint and format check
contracts-check:
    buf lint
    buf format --diff --exit-code

# YAML/OpenAPI parse smoke check
openapi-check:
    yq eval '.' crates/contracts/openapi/openapi.yaml > /dev/null

# Helm lint and Kubernetes schema validation
helm-check:
    helm lint deploy/helm/gridforge -f deploy/envs/staging/values.yaml
    helm lint deploy/helm/gridforge -f deploy/envs/prod/values.yaml
    helm template gridforge deploy/helm/gridforge -f deploy/envs/staging/values.yaml --namespace staging | kubeconform -strict -summary -kubernetes-version 1.32.0
    helm template gridforge deploy/helm/gridforge -f deploy/envs/prod/values.yaml --namespace prod | kubeconform -strict -summary -kubernetes-version 1.32.0

# Validate the Postgres manifest against the Kubernetes schema
postgres-check:
    kubectl kustomize deploy/postgres | kubeconform -strict -summary -kubernetes-version 1.32.0
    kubeconform -strict -summary -kubernetes-version 1.32.0 deploy/postgres/storageclass.yaml

# Validate Argo CD application manifests
argocd-check:
    kubectl kustomize deploy/argocd/apps | kubeconform -strict -summary -ignore-missing-schemas -kubernetes-version 1.32.0

# Validate the phase-gate Job, ServiceAccount and RBAC
phase-gate-check:
    kubectl kustomize deploy/phase-gate | kubeconform -strict -summary -kubernetes-version 1.32.0

# Validate the Redpanda values and topic Job against the Kubernetes schema
redpanda-check:
    yq eval '.spec.source.helm.valuesObject' deploy/argocd/apps/redpanda-staging.yaml > /tmp/gridforge-redpanda-values.yaml
    helm template redpanda redpanda/redpanda --version 26.3.1 -f /tmp/gridforge-redpanda-values.yaml --namespace staging | kubeconform -strict -summary -kubernetes-version 1.32.0
    yq eval '.spec.source.helm.valuesObject' deploy/argocd/apps/redpanda-prod.yaml > /tmp/gridforge-redpanda-prod-values.yaml
    helm template redpanda redpanda/redpanda --version 26.3.1 -f /tmp/gridforge-redpanda-prod-values.yaml --namespace prod | kubeconform -strict -summary -kubernetes-version 1.32.0
    kubectl kustomize deploy/redpanda | kubeconform -strict -summary -kubernetes-version 1.32.0
    kubectl kustomize deploy/redpanda-prod | kubeconform -strict -summary -kubernetes-version 1.32.0

# Layering scan; fails on violations
layering-check:
    cargo xtask check-layering

# All tests via nextest
test:
    cargo nextest run --workspace

# Database integration tests against a disposable Postgres
test-db:
    scripts/with-postgres.sh bash -c 'cargo nextest run -p gridforge-store --features db-tests --test migrations && cargo nextest run -p grid-forge --features db-tests --test walking_skeleton'

# Run the proofs for gates 0..N against an environment: just prove 3 staging
# Gates are delivery milestones; the runner calls them phases in its output.
# Add --allow-pending while a gate is under development.
# see prove/env/staging.env before running against a cluster environment
prove phase env="local" *flags:
    cargo run -p gridforge-prove --quiet -- {{phase}} {{env}} {{flags}}

# List every registered check
prove-list:
    cargo run -p gridforge-prove --quiet -- --list

# Verify registry and check implementations agree; also checks local planning docs when present
prove-lint:
    cargo run -p gridforge-prove --quiet -- --lint

# Maintainer-only: print the filled-in AI prompt for a gate (requires local docs)
phase-prompt n:
    @cat docs/prompts/phase-{{n}}.md

# Maintainer-only: create the next ADR from the template (requires local docs)
adr title:
    #!/usr/bin/env bash
    set -euo pipefail
    last=$(ls docs/adr | grep -E '^[0-9]{4}-' | sort | tail -1 | cut -c1-4)
    n=$(printf '%04d' $((10#${last:-0000} + 1)))
    slug=$(echo "{{title}}" | tr '[:upper:]' '[:lower:]' | tr -cs 'a-z0-9' '-' | sed 's/^-//; s/-$//')
    sed "s/^# ADR NNNN: .*/# ADR $n: {{title}}/; s/YYYY-MM-DD/$(date +%F)/" docs/adr/0000-template.md > "docs/adr/$n-$slug.md"
    echo "created docs/adr/$n-$slug.md"
