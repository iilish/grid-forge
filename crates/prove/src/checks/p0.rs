use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::Value;

use super::check;
use crate::model::{Check, CheckError, CheckOutcome, Ctx, HttpResponse};

const DASHBOARD_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(250);

static DATA_BUILD_SHA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"data-build-sha="([^"]*)""#).expect("data-build-sha pattern is valid")
});

static SHA256_DIGEST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"sha256:[0-9a-f]{64}").expect("sha256 digest pattern is valid"));

pub(super) fn register(checks: &mut Vec<Check>) {
    checks.push(check!("P0-A1", p0_send_test_event_appears_in_dashboard));
    checks.push(check!("P0-A2", p0_page_build_sha_matches_running_digest));
    checks.push(check!("P0-A3", p0_readyz_tracks_database_availability));
    checks.push(check!("P0-A4", p0_staging_and_prod_run_same_digest));
    checks.push(check!("P0-A5", p0_pr_pipeline_median_under_ten_minutes));
    checks.push(check!("P0-A6", p0_merge_to_staging_lead_time_recorded));
    checks.push(check!("P0-S1", p0_channel_full_drops_are_counted));
    checks.push(check!("P0-S2", p0_page_build_sha_is_current));
    checks.push(check!("P0-S3", p0_deployed_app_passes_smoke_test));
    checks.push(check!("P0-S4", p0_running_image_is_signed_and_scanned));
    checks.push(check!("P0-S5", p0_worker_retry_exhaustion_is_counted));
    checks.push(check!("P0-S6", p0_readyz_is_not_ready_while_draining));
    checks.push(check!("P0-R1", p0_rollback_to_previous_digest_is_recorded));
}

fn p0_send_test_event_appears_in_dashboard(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    send_test_event_and_wait(ctx)?;
    Ok(CheckOutcome::Pass)
}

fn p0_page_build_sha_matches_running_digest(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    let sha = page_build_sha(ctx)?;
    let Some(expected) = expected_build_sha(ctx) else {
        return Ok(CheckOutcome::Pending(
            "PROVE_EXPECTED_BUILD_SHA is not set; cannot verify the page build SHA".to_string(),
        ));
    };
    if kube_namespace(ctx).is_some() {
        let deployment = deployment_name(ctx);
        let annotation = deployment_annotation(ctx, deployment, "gridforge.io/build-sha")?;
        if annotation != sha {
            return Err(CheckError::new(format!(
                "page build SHA '{sha}' does not match deployment annotation '{annotation}'"
            )));
        }
        if annotation != expected {
            return Err(CheckError::new(format!(
                "deployment annotation '{annotation}' does not match PROVE_EXPECTED_BUILD_SHA '{expected}'"
            )));
        }
        let image = deployment_image(ctx, deployment)?;
        let digest = deployment_annotation(ctx, deployment, "gridforge.io/image-digest")?;
        if digest.is_empty() || !image.ends_with(&format!("@{digest}")) {
            return Err(CheckError::new(format!(
                "deployment image '{image}' is not pinned to annotated digest '{digest}'"
            )));
        }
        return Ok(CheckOutcome::Pass);
    }
    if sha != expected {
        return Err(CheckError::new(format!(
            "page build SHA '{sha}' does not match PROVE_EXPECTED_BUILD_SHA '{expected}'"
        )));
    }
    Ok(CheckOutcome::Pass)
}

fn p0_readyz_tracks_database_availability(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    if let Some(namespace) = kube_namespace(ctx) {
        let statefulset = ctx
            .get("PROVE_POSTGRES_STATEFULSET")
            .filter(|name| !name.is_empty())
            .unwrap_or("postgres");
        let mut guard = StatefulSetScaleGuard::new(namespace, statefulset);
        scale_statefulset(namespace, statefulset, 0)?;

        let detection = wait_for_readyz(ctx, false, Duration::from_secs(30));
        if !detection.ok {
            return Err(CheckError::new(format!(
                "/readyz never returned non-200 within 30 s while Postgres was scaled down ({})",
                detection.last
            )));
        }

        scale_statefulset(namespace, statefulset, 1)?;
        guard.disarm();

        let recovery = wait_for_readyz(ctx, true, Duration::from_secs(60));
        if !recovery.ok {
            return Err(CheckError::new(format!(
                "/readyz never returned 200 within 60 s after Postgres was restored ({})",
                recovery.last
            )));
        }

        return Ok(CheckOutcome::Pass);
    }

    let Some(container) = ctx
        .get("PROVE_DB_CONTAINER")
        .filter(|name| !name.is_empty())
    else {
        return Ok(CheckOutcome::Pending(
            "set PROVE_DB_CONTAINER to the database container name to run this check".to_string(),
        ));
    };

    let mut guard = ContainerRestartGuard::new(container);
    docker(container, "stop")?;

    let detection = wait_for_readyz(ctx, false, Duration::from_secs(30));
    if !detection.ok {
        return Err(CheckError::new(format!(
            "/readyz never returned non-200 within 30 s while the database was stopped ({})",
            detection.last
        )));
    }

    docker(container, "start")?;
    guard.disarm();

    let recovery = wait_for_readyz(ctx, true, Duration::from_secs(60));
    if !recovery.ok {
        return Err(CheckError::new(format!(
            "/readyz never returned 200 within 60 s after the database restarted ({})",
            recovery.last
        )));
    }

    Ok(CheckOutcome::Pass)
}

fn p0_staging_and_prod_run_same_digest(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    let Some(staging_namespace) = kube_namespace(ctx) else {
        return Ok(CheckOutcome::Pending(
            "needs staging and prod clusters so both running image digests can be compared"
                .to_string(),
        ));
    };
    let prod_namespace = ctx
        .get("PROD_NAMESPACE")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("prod");
    let staging_deployment = deployment_name(ctx);
    let prod_deployment = ctx
        .get("PROD_DEPLOYMENT")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("gridforge-prod");

    let staging_digest = deployment_annotation_in(
        staging_namespace,
        staging_deployment,
        "gridforge.io/image-digest",
    )?;
    let prod_digest =
        deployment_annotation_in(prod_namespace, prod_deployment, "gridforge.io/image-digest")?;
    if staging_digest.is_empty() || prod_digest.is_empty() {
        return Err(CheckError::new(
            "staging or prod deployment is missing gridforge.io/image-digest",
        ));
    }
    if staging_digest != prod_digest {
        return Err(CheckError::new(format!(
            "staging digest '{staging_digest}' differs from prod digest '{prod_digest}'"
        )));
    }

    let staging_image = deployment_image_in(staging_namespace, staging_deployment)?;
    let prod_image = deployment_image_in(prod_namespace, prod_deployment)?;
    if !staging_image.ends_with(&format!("@{staging_digest}")) {
        return Err(CheckError::new(format!(
            "staging image '{staging_image}' is not pinned to '{staging_digest}'"
        )));
    }
    if !prod_image.ends_with(&format!("@{prod_digest}")) {
        return Err(CheckError::new(format!(
            "prod image '{prod_image}' is not pinned to '{prod_digest}'"
        )));
    }

    let staging_pod_digest = pod_image_digest(staging_namespace)?;
    let prod_pod_digest = pod_image_digest(prod_namespace)?;
    if staging_pod_digest != staging_digest {
        return Err(CheckError::new(format!(
            "staging pod imageID digest '{staging_pod_digest}' differs from deployment digest '{staging_digest}'"
        )));
    }
    if prod_pod_digest != prod_digest {
        return Err(CheckError::new(format!(
            "prod pod imageID digest '{prod_pod_digest}' differs from deployment digest '{prod_digest}'"
        )));
    }

    let repository = github_repo(ctx)?;
    let staging_values = github_raw(
        ctx,
        &format!(
            "https://raw.githubusercontent.com/{repository}/deploy/deploy/envs/staging/values.yaml"
        ),
    )?;
    let prod_values = github_raw(
        ctx,
        &format!(
            "https://raw.githubusercontent.com/{repository}/main/deploy/envs/prod/values.yaml"
        ),
    )?;
    let staging_values_digest = image_digest_from_values(&staging_values)?;
    let prod_values_digest = image_digest_from_values(&prod_values)?;
    if staging_values_digest != staging_digest {
        return Err(CheckError::new(format!(
            "staging values digest '{staging_values_digest}' differs from deployment digest '{staging_digest}'"
        )));
    }
    if prod_values_digest != prod_digest {
        return Err(CheckError::new(format!(
            "prod values digest '{prod_values_digest}' differs from deployment digest '{prod_digest}'"
        )));
    }

    Ok(CheckOutcome::Pass)
}

fn p0_pr_pipeline_median_under_ten_minutes(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    if github_token(ctx).is_none() {
        return Ok(CheckOutcome::Pending(
            "GH_TOKEN with Actions read is required to load the last 10 completed PR runs"
                .to_string(),
        ));
    }
    let repository = github_repo(ctx)?;
    let url = format!(
        "{}/repos/{repository}/actions/runs?event=pull_request&status=completed&per_page=50",
        github_api_url(ctx)
    );
    let json = github_json(ctx, &url)?;
    let runs = json
        .get("workflow_runs")
        .and_then(Value::as_array)
        .ok_or_else(|| CheckError::new("GitHub Actions response has no workflow_runs array"))?;

    let now = Utc::now();
    let mut durations = Vec::new();
    for run in runs {
        let conclusion = run.get("conclusion").and_then(Value::as_str).unwrap_or("");
        if conclusion == "cancelled" {
            continue;
        }
        let Some(created_at) = run.get("created_at").and_then(Value::as_str) else {
            continue;
        };
        let Some(updated_at) = run.get("updated_at").and_then(Value::as_str) else {
            continue;
        };
        let created_at = parse_utc(created_at, "workflow run created_at")?;
        let updated_at = parse_utc(updated_at, "workflow run updated_at")?;
        if now.signed_duration_since(created_at) > chrono::Duration::days(30) {
            continue;
        }
        let seconds = updated_at.signed_duration_since(created_at).num_seconds();
        if seconds < 0 {
            continue;
        }
        let seconds = seconds as f64;
        durations.push(seconds);
        record_metric(ctx, "pr_run_duration_s", seconds)?;
        if durations.len() == 10 {
            break;
        }
    }

    if durations.len() < 10 {
        return Ok(CheckOutcome::Pending(format!(
            "need 10 completed pull_request runs from the last 30 days; found {}",
            durations.len()
        )));
    }

    let median = median(&mut durations);
    record_metric(ctx, "pr_median_s", median)?;
    if median > 600.0 {
        return Err(CheckError::new(format!(
            "PR pipeline median is {median:.0} s, above the 600 s threshold"
        )));
    }

    Ok(CheckOutcome::Pass)
}

fn p0_merge_to_staging_lead_time_recorded(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    if kube_namespace(ctx).is_none() {
        return Ok(CheckOutcome::Pending(
            "needs a recorded merge-to-staging Argo CD sync for the current main revision"
                .to_string(),
        ));
    }

    let deployment = deployment_name(ctx);
    let build_sha = deployment_annotation(ctx, deployment, "gridforge.io/build-sha")?;
    if build_sha.is_empty() {
        return Err(CheckError::new(
            "staging deployment is missing gridforge.io/build-sha",
        ));
    }
    if let Some(head_sha) = ctx.get("HEAD_SHA").filter(|value| !value.trim().is_empty())
        && head_sha != build_sha
    {
        return Err(CheckError::new(format!(
            "HEAD_SHA '{head_sha}' differs from staging build SHA '{build_sha}'"
        )));
    }

    let argo_namespace = ctx
        .get("ARGOCD_NAMESPACE")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("argocd");
    let argo_app = ctx
        .get("PROVE_ARGO_APP")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("gridforge-staging");
    let application = kubectl(&[
        "get",
        "application",
        argo_app,
        "-n",
        argo_namespace,
        "-o",
        "json",
    ])?;
    let application: Value = serde_json::from_str(&application).map_err(|error| {
        CheckError::new(format!("Argo Application output is not JSON: {error}"))
    })?;

    let phase = application
        .pointer("/status/operationState/phase")
        .and_then(Value::as_str)
        .unwrap_or("");
    if phase != "Succeeded" {
        return Ok(CheckOutcome::Pending(format!(
            "no successful Argo sync recorded for '{argo_app}' (phase: {phase})"
        )));
    }
    let health = application
        .pointer("/status/health/status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if health != "Healthy" {
        return Err(CheckError::new(format!(
            "Argo Application '{argo_app}' is not Healthy (health: {health})"
        )));
    }
    let finished_at = application
        .pointer("/status/operationState/finishedAt")
        .and_then(Value::as_str)
        .ok_or_else(|| CheckError::new("Argo Application has no operationState.finishedAt"))?;
    let finished_at = parse_utc(finished_at, "Argo sync finishedAt")?;

    let repository = github_repo(ctx)?;
    let commit_url = format!(
        "{}/repos/{repository}/commits/{build_sha}",
        github_api_url(ctx)
    );
    let commit = github_json(ctx, &commit_url)?;
    let committed_at = commit
        .pointer("/commit/committer/date")
        .and_then(Value::as_str)
        .ok_or_else(|| CheckError::new("GitHub commit has no committer date"))?;
    let committed_at = parse_utc(committed_at, "commit committer date")?;
    let seconds = finished_at
        .signed_duration_since(committed_at)
        .num_seconds();
    if seconds < 0 {
        return Err(CheckError::new(format!(
            "Argo sync finished before commit {build_sha} by {} s",
            -seconds
        )));
    }

    record_metric(ctx, "merge_to_staging_s", seconds as f64)?;
    Ok(CheckOutcome::Pass)
}

fn p0_channel_full_drops_are_counted(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    run_self_test(ctx, "channel-full")
}

fn p0_page_build_sha_is_current(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    let Some(_namespace) = kube_namespace(ctx) else {
        return Ok(CheckOutcome::Pending(
            "requires deployed metadata: deployment annotation, running digest, registry revision"
                .to_string(),
        ));
    };

    let deployment = deployment_name(ctx);
    let page = page_build_sha(ctx)?;
    let annotation = deployment_annotation(ctx, deployment, "gridforge.io/build-sha")?;
    if page != annotation {
        return Err(CheckError::new(format!(
            "page build SHA '{page}' does not match deployment annotation '{annotation}'"
        )));
    }

    if let Some(expected) = expected_build_sha(ctx)
        && annotation != expected
    {
        return Err(CheckError::new(format!(
            "deployment annotation '{annotation}' does not match PROVE_EXPECTED_BUILD_SHA '{expected}'"
        )));
    }

    let image = deployment_image(ctx, deployment)?;
    let digest = deployment_annotation(ctx, deployment, "gridforge.io/image-digest")?;
    if digest.is_empty() || !image.ends_with(&format!("@{digest}")) {
        return Err(CheckError::new(format!(
            "deployment image '{image}' is not pinned to annotated digest '{digest}'"
        )));
    }

    Ok(CheckOutcome::Pass)
}

fn p0_deployed_app_passes_smoke_test(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    let health = ctx.get_path("/healthz")?;
    if health.status != 200 {
        return Err(CheckError::new(format!(
            "deploy is green but the app is broken: GET /healthz returned {} ({})",
            health.status,
            health.preview()
        )));
    }

    let ready = ctx.get_path("/readyz")?;
    if ready.status != 200 {
        return Err(CheckError::new(format!(
            "deploy is green but the app is not ready: GET /readyz returned {} ({})",
            ready.status,
            ready.preview()
        )));
    }

    send_test_event_and_wait(ctx)?;
    Ok(CheckOutcome::Pass)
}

fn p0_running_image_is_signed_and_scanned(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    if kube_namespace(ctx).is_none() {
        return Ok(CheckOutcome::Pending(
            "needs a cluster plus cosign/crane to verify the signature and vulnerability attestation of the running digest"
                .to_string(),
        ));
    }

    let deployment = deployment_name(ctx);
    let image = deployment_image(ctx, deployment)?;
    let digest = deployment_annotation(ctx, deployment, "gridforge.io/image-digest")?;
    if digest.is_empty() {
        return Err(CheckError::new(
            "deployment is missing the gridforge.io/image-digest annotation",
        ));
    }

    let image_ref = if image.contains('@') {
        image.clone()
    } else {
        let repository = image
            .rsplit_once(':')
            .map(|(repo, _)| repo)
            .unwrap_or(&image);
        format!("{repository}@{digest}")
    };
    let repository = image_ref
        .split_once('@')
        .map(|(repo, _)| repo.to_string())
        .ok_or_else(|| CheckError::new(format!("image reference '{image_ref}' has no digest")))?;
    let github_repo = ctx
        .get("GH_REPO")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| CheckError::new("GH_REPO is required to verify the signing identity"))?;
    let identity =
        format!("https://github.com/{github_repo}/.github/workflows/release.yml@refs/heads/main");
    let issuer = "https://token.actions.githubusercontent.com";

    run_quiet(
        "cosign",
        &[
            "verify",
            "--certificate-identity",
            &identity,
            "--certificate-oidc-issuer",
            issuer,
            &image_ref,
        ],
    )?;

    let manifest = Command::new("crane")
        .args(["manifest", &image_ref])
        .output()
        .map_err(|error| CheckError::new(format!("failed to run `crane manifest`: {error}")))?;
    if !manifest.status.success() {
        return Err(CheckError::new(format!(
            "`crane manifest {image_ref}` failed: {}",
            String::from_utf8_lossy(&manifest.stderr).trim()
        )));
    }
    let manifest: Value = serde_json::from_slice(&manifest.stdout)
        .map_err(|error| CheckError::new(format!("crane manifest output is not JSON: {error}")))?;
    let manifests = manifest
        .get("manifests")
        .and_then(Value::as_array)
        .ok_or_else(|| CheckError::new("crane manifest output has no manifests array"))?;
    let mut platforms = 0;
    for entry in manifests {
        let os = entry
            .get("platform")
            .and_then(|platform| platform.get("os"))
            .and_then(Value::as_str);
        if os != Some("linux") {
            continue;
        }
        let Some(child_digest) = entry.get("digest").and_then(Value::as_str) else {
            continue;
        };
        platforms += 1;
        for attestation_type in ["spdxjson", "vuln"] {
            run_quiet(
                "cosign",
                &[
                    "verify-attestation",
                    "--type",
                    attestation_type,
                    "--certificate-identity",
                    &identity,
                    "--certificate-oidc-issuer",
                    issuer,
                    &format!("{repository}@{child_digest}"),
                ],
            )?;
        }
    }
    if platforms == 0 {
        return Err(CheckError::new(
            "crane manifest output has no linux platform manifests",
        ));
    }

    Ok(CheckOutcome::Pass)
}

fn p0_worker_retry_exhaustion_is_counted(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    run_self_test(ctx, "db-retry")
}

fn p0_readyz_is_not_ready_while_draining(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    run_self_test(ctx, "drain")
}

fn run_self_test(ctx: &Ctx, self_test: &str) -> Result<CheckOutcome, CheckError> {
    if let Some(namespace) = kube_namespace(ctx) {
        let pod = app_pod(namespace)?;
        let output = Command::new("kubectl")
            .args([
                "exec",
                "-n",
                namespace,
                &pod,
                "--",
                "gridforge",
                "self-test",
                self_test,
            ])
            .output()
            .map_err(|error| {
                CheckError::new(format!(
                    "failed to run `kubectl exec ... gridforge self-test {self_test}`: {error}"
                ))
            })?;
        if !output.status.success() {
            let mut reason = format!(
                "`gridforge self-test {self_test}` in pod {pod} exited with {}",
                output.status
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            if !stdout.trim().is_empty() {
                reason.push_str(&format!("\nstdout:\n{}", stdout.trim()));
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.trim().is_empty() {
                reason.push_str(&format!("\nstderr:\n{}", stderr.trim()));
            }
            return Err(CheckError::new(reason));
        }
        return Ok(CheckOutcome::Pass);
    }

    let root = repo_root();
    let (program, arguments) = match ctx.get("GRIDFORGE_BIN").filter(|value| !value.is_empty()) {
        Some(binary) => (
            PathBuf::from(binary),
            vec!["self-test".to_string(), self_test.to_string()],
        ),
        None => (
            PathBuf::from(std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string())),
            vec![
                "run".to_string(),
                "-p".to_string(),
                "grid-forge".to_string(),
                "--quiet".to_string(),
                "--".to_string(),
                "self-test".to_string(),
                self_test.to_string(),
            ],
        ),
    };

    let output = Command::new(&program)
        .args(&arguments)
        .current_dir(&root)
        .output()
        .map_err(|error| {
            CheckError::new(format!(
                "failed to run `{} {}`: {error}",
                program.display(),
                arguments.join(" ")
            ))
        })?;

    if !output.status.success() {
        let mut reason = format!(
            "`{} {}` exited with {}",
            program.display(),
            arguments.join(" "),
            output.status
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !stdout.trim().is_empty() {
            reason.push_str(&format!("\nstdout:\n{}", stdout.trim()));
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.trim().is_empty() {
            reason.push_str(&format!("\nstderr:\n{}", stderr.trim()));
        }
        return Err(CheckError::new(reason));
    }

    Ok(CheckOutcome::Pass)
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .to_path_buf()
}

fn p0_rollback_to_previous_digest_is_recorded(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    if kube_namespace(ctx).is_none() {
        return Ok(CheckOutcome::Pending(
            "needs two deployed digests and a completed rollback drill".to_string(),
        ));
    }

    let repository = github_repo(ctx)?;
    let url = format!(
        "https://raw.githubusercontent.com/{repository}/deploy/prove/evidence/rollback.json"
    );
    let response = github_get(ctx, &url, github_token(ctx))?;
    if response.status == 404 {
        return Ok(CheckOutcome::Pending(
            "no rollback evidence found on the deploy branch".to_string(),
        ));
    }
    if response.status != 200 {
        return Err(CheckError::new(format!(
            "GET {url} returned {} ({})",
            response.status,
            response.preview()
        )));
    }

    let evidence: Value = serde_json::from_str(&response.body)
        .map_err(|error| CheckError::new(format!("rollback evidence is not JSON: {error}")))?;
    let from_digest = evidence
        .get("from_digest")
        .and_then(Value::as_str)
        .ok_or_else(|| CheckError::new("rollback evidence has no from_digest"))?;
    let to_digest = evidence
        .get("to_digest")
        .and_then(Value::as_str)
        .ok_or_else(|| CheckError::new("rollback evidence has no to_digest"))?;
    if !is_sha256(from_digest) || !is_sha256(to_digest) {
        return Err(CheckError::new(
            "rollback evidence digests must be full sha256 digests",
        ));
    }
    if from_digest == to_digest {
        return Err(CheckError::new(
            "rollback evidence from_digest and to_digest are identical",
        ));
    }

    let staging_digest =
        deployment_annotation(ctx, deployment_name(ctx), "gridforge.io/image-digest")?;
    if staging_digest.is_empty() {
        return Err(CheckError::new(
            "staging deployment is missing gridforge.io/image-digest",
        ));
    }
    if to_digest != staging_digest {
        return Err(CheckError::new(format!(
            "rollback evidence to_digest '{to_digest}' differs from current staging digest '{staging_digest}'"
        )));
    }

    let started_at = evidence
        .get("started_at")
        .and_then(Value::as_str)
        .ok_or_else(|| CheckError::new("rollback evidence has no started_at"))?;
    let finished_at = evidence
        .get("finished_at")
        .and_then(Value::as_str)
        .ok_or_else(|| CheckError::new("rollback evidence has no finished_at"))?;
    let started_at = parse_utc(started_at, "rollback started_at")?;
    let finished_at = parse_utc(finished_at, "rollback finished_at")?;
    if finished_at < started_at {
        return Err(CheckError::new(
            "rollback evidence finished_at is before started_at",
        ));
    }
    let seconds = evidence
        .get("seconds")
        .and_then(Value::as_i64)
        .or_else(|| {
            evidence
                .get("seconds")
                .and_then(Value::as_f64)
                .map(|v| v as i64)
        })
        .ok_or_else(|| CheckError::new("rollback evidence has no seconds"))?;
    let computed = finished_at.signed_duration_since(started_at).num_seconds();
    if (computed - seconds).abs() > 1 {
        return Err(CheckError::new(format!(
            "rollback evidence seconds {seconds} does not match timestamps ({computed} s)"
        )));
    }

    record_metric(ctx, "rollback_s", seconds as f64)?;
    Ok(CheckOutcome::Pass)
}

pub(super) fn github_get(
    ctx: &Ctx,
    url: &str,
    token: Option<&str>,
) -> Result<HttpResponse, CheckError> {
    let authorization = token.map(|token| format!("Bearer {token}"));
    let mut headers = vec![
        ("Accept", "application/vnd.github+json"),
        ("X-GitHub-Api-Version", "2022-11-28"),
        ("User-Agent", "gridforge-prove"),
    ];
    if let Some(value) = authorization.as_deref() {
        headers.push(("Authorization", value));
    }
    ctx.get_url(url, &headers)
}

pub(super) fn github_json(ctx: &Ctx, url: &str) -> Result<Value, CheckError> {
    let response = github_get(ctx, url, github_token(ctx))?;
    if response.status != 200 {
        return Err(CheckError::new(format!(
            "GET {url} returned {} ({})",
            response.status,
            response.preview()
        )));
    }
    serde_json::from_str(&response.body)
        .map_err(|error| CheckError::new(format!("GET {url} returned invalid JSON: {error}")))
}

pub(super) fn github_raw(ctx: &Ctx, url: &str) -> Result<String, CheckError> {
    let response = github_get(ctx, url, github_token(ctx))?;
    if response.status != 200 {
        return Err(CheckError::new(format!(
            "GET {url} returned {} ({})",
            response.status,
            response.preview()
        )));
    }
    Ok(response.body)
}

pub(super) fn github_token(ctx: &Ctx) -> Option<&str> {
    ctx.get("GH_TOKEN").filter(|value| !value.trim().is_empty())
}

pub(super) fn github_repo(ctx: &Ctx) -> Result<&str, CheckError> {
    ctx.get("GH_REPO")
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| CheckError::new("GH_REPO is required for GitHub checks"))
}

fn github_api_url(ctx: &Ctx) -> &str {
    ctx.get("GITHUB_API_URL")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("https://api.github.com")
}

pub(super) fn parse_utc(value: &str, label: &str) -> Result<DateTime<Utc>, CheckError> {
    DateTime::parse_from_rfc3339(value)
        .map(|value| value.with_timezone(&Utc))
        .map_err(|error| CheckError::new(format!("{label} is not RFC3339: {error}")))
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(|left, right| {
        left.partial_cmp(right)
            .expect("workflow durations are finite")
    });
    let middle = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[middle - 1] + values[middle]) / 2.0
    } else {
        values[middle]
    }
}

pub(super) fn record_metric(ctx: &Ctx, name: &str, value: f64) -> Result<(), CheckError> {
    let path = repo_root()
        .join("prove")
        .join("results")
        .join("metrics.tsv");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            CheckError::new(format!("failed to create {}: {error}", parent.display()))
        })?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| CheckError::new(format!("failed to open {}: {error}", path.display())))?;
    let environment = ctx.get("GP_ENV").unwrap_or("local");
    writeln!(
        file,
        "{}\t{}\t{}\t{}",
        Utc::now().to_rfc3339(),
        environment,
        name,
        value
    )
    .map_err(|error| CheckError::new(format!("failed to write {}: {error}", path.display())))?;
    Ok(())
}

fn image_digest_from_values(body: &str) -> Result<String, CheckError> {
    let mut in_image = false;
    for line in body.lines() {
        let trimmed = line.trim();
        if !line.starts_with(' ') && !line.starts_with('\t') {
            in_image = trimmed == "image:";
            continue;
        }
        if !in_image {
            continue;
        }
        let Some(value) = trimmed.strip_prefix("digest:") else {
            continue;
        };
        let digest = value
            .trim()
            .trim_matches(|character| character == '"' || character == '\'');
        if !is_sha256(digest) {
            return Err(CheckError::new(format!(
                "values image.digest '{digest}' is not a full sha256 digest"
            )));
        }
        return Ok(digest.to_string());
    }
    Err(CheckError::new("values file has no image.digest"))
}

fn pod_image_digest(namespace: &str) -> Result<String, CheckError> {
    let pod = app_pod(namespace)?;
    let image_id = kubectl(&[
        "get",
        "pod",
        &pod,
        "-n",
        namespace,
        "-o",
        "jsonpath={.status.containerStatuses[0].imageID}",
    ])?;
    digest_from_text(&image_id).ok_or_else(|| {
        CheckError::new(format!(
            "pod '{pod}' imageID '{image_id}' has no sha256 digest"
        ))
    })
}

fn digest_from_text(value: &str) -> Option<String> {
    SHA256_DIGEST
        .find(value)
        .map(|digest| digest.as_str().to_string())
}

pub(super) fn is_sha256(value: &str) -> bool {
    value.len() == 71
        && SHA256_DIGEST
            .find(value)
            .is_some_and(|digest| digest.start() == 0 && digest.end() == value.len())
}

fn expected_build_sha(ctx: &Ctx) -> Option<&str> {
    ctx.get("PROVE_EXPECTED_BUILD_SHA")
        .filter(|value| !value.trim().is_empty())
}

pub(super) fn kube_namespace(ctx: &Ctx) -> Option<&str> {
    ctx.get("KUBE_NAMESPACE")
        .filter(|value| !value.trim().is_empty())
}

pub(super) fn deployment_name(ctx: &Ctx) -> &str {
    ctx.get("PROVE_DEPLOYMENT")
        .filter(|value| !value.is_empty())
        .unwrap_or("gridforge")
}

pub(super) fn deployment_annotation(
    ctx: &Ctx,
    deployment: &str,
    key: &str,
) -> Result<String, CheckError> {
    let namespace = kube_namespace(ctx)
        .ok_or_else(|| CheckError::new("KUBE_NAMESPACE is required for cluster checks"))?;
    deployment_annotation_in(namespace, deployment, key)
}

pub(super) fn deployment_annotation_in(
    namespace: &str,
    deployment: &str,
    key: &str,
) -> Result<String, CheckError> {
    let path = format!(
        "jsonpath={{.metadata.annotations.{}}}",
        key.replace('.', "\\.")
    );
    kubectl(&[
        "get",
        "deployment",
        deployment,
        "-n",
        namespace,
        "-o",
        &path,
    ])
}

fn deployment_image(ctx: &Ctx, deployment: &str) -> Result<String, CheckError> {
    let namespace = kube_namespace(ctx)
        .ok_or_else(|| CheckError::new("KUBE_NAMESPACE is required for cluster checks"))?;
    deployment_image_in(namespace, deployment)
}

fn deployment_image_in(namespace: &str, deployment: &str) -> Result<String, CheckError> {
    kubectl(&[
        "get",
        "deployment",
        deployment,
        "-n",
        namespace,
        "-o",
        "jsonpath={.spec.template.spec.containers[0].image}",
    ])
}

fn app_pod(namespace: &str) -> Result<String, CheckError> {
    let pod = kubectl(&[
        "get",
        "pods",
        "-n",
        namespace,
        "-l",
        "app.kubernetes.io/name=gridforge,app.kubernetes.io/component=app",
        "-o",
        "jsonpath={.items[0].metadata.name}",
    ])?;
    if pod.is_empty() {
        return Err(CheckError::new(format!(
            "no running app pod found in namespace '{namespace}'"
        )));
    }
    Ok(pod)
}

fn kubectl(args: &[&str]) -> Result<String, CheckError> {
    let output = Command::new("kubectl")
        .args(args)
        .output()
        .map_err(|error| CheckError::new(format!("failed to run `kubectl`: {error}")))?;
    if !output.status.success() {
        return Err(CheckError::new(format!(
            "`kubectl {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn scale_statefulset(namespace: &str, name: &str, replicas: u32) -> Result<(), CheckError> {
    let replicas = format!("--replicas={replicas}");
    kubectl(&["scale", "statefulset", name, "-n", namespace, &replicas])?;
    Ok(())
}

fn run_quiet(program: &str, args: &[&str]) -> Result<(), CheckError> {
    let output = Command::new(program)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| CheckError::new(format!("failed to run `{program}`: {error}")))?;
    if !output.status.success() {
        return Err(CheckError::new(format!(
            "`{program} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

struct StatefulSetScaleGuard {
    namespace: String,
    name: String,
    armed: bool,
}

impl StatefulSetScaleGuard {
    fn new(namespace: &str, name: &str) -> Self {
        Self {
            namespace: namespace.to_string(),
            name: name.to_string(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StatefulSetScaleGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = scale_statefulset(&self.namespace, &self.name, 1);
        }
    }
}

fn page_build_sha(ctx: &Ctx) -> Result<String, CheckError> {
    let page = ctx.get_path("/")?;
    if page.status != 200 {
        return Err(CheckError::new(format!(
            "GET / returned {} instead of 200 ({})",
            page.status,
            page.preview()
        )));
    }
    let captures = DATA_BUILD_SHA
        .captures(&page.body)
        .ok_or_else(|| CheckError::new("dashboard page is missing the data-build-sha attribute"))?;
    let sha = captures
        .get(1)
        .map(|value| value.as_str())
        .unwrap_or_default();
    if sha.is_empty() {
        return Err(CheckError::new(
            "dashboard page has an empty data-build-sha attribute",
        ));
    }
    Ok(sha.to_string())
}

fn send_test_event_and_wait(ctx: &Ctx) -> Result<(), CheckError> {
    let response = ctx.post_path("/events/test", &[("Accept", "application/json")])?;
    if response.status != 202 {
        return Err(CheckError::new(format!(
            "POST /events/test: expected 202, got {} ({})",
            response.status,
            response.preview()
        )));
    }

    let payload: Value = serde_json::from_str(&response.body).map_err(|error| {
        CheckError::new(format!(
            "POST /events/test: response is not JSON ({error}): {}",
            response.preview()
        ))
    })?;
    let id = payload
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            CheckError::new(format!(
                "POST /events/test: response has no id: {}",
                response.preview()
            ))
        })?;

    let deadline = Instant::now() + DASHBOARD_TIMEOUT;
    let mut last: String;
    loop {
        match ctx.get_path("/") {
            Ok(page) => {
                if page.status == 200 && page.body.contains(id) {
                    return Ok(());
                }
                last = format!("GET / returned {}", page.status);
            }
            Err(error) => last = error.to_string(),
        }

        if Instant::now() >= deadline {
            return Err(CheckError::new(format!(
                "event {id} did not appear on the dashboard within 5 s ({last})"
            )));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

struct ReadyzWait {
    ok: bool,
    last: String,
}

fn wait_for_readyz(ctx: &Ctx, want_200: bool, timeout: Duration) -> ReadyzWait {
    let deadline = Instant::now() + timeout;
    let mut last: String;
    loop {
        match ctx.get_path("/readyz") {
            Ok(response) => {
                last = format!("/readyz returned {}", response.status);
                if (response.status == 200) == want_200 {
                    return ReadyzWait { ok: true, last };
                }
            }
            Err(error) => last = error.to_string(),
        }

        if Instant::now() >= deadline {
            return ReadyzWait { ok: false, last };
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

struct ContainerRestartGuard {
    name: String,
    armed: bool,
}

impl ContainerRestartGuard {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ContainerRestartGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = Command::new("docker")
                .args(["start", &self.name])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn docker(container: &str, action: &str) -> Result<(), CheckError> {
    let output = Command::new("docker")
        .args([action, container])
        .output()
        .map_err(|error| {
            CheckError::new(format!(
                "failed to run `docker {action} {container}`: {error}"
            ))
        })?;
    if !output.status.success() {
        return Err(CheckError::new(format!(
            "`docker {action} {container}` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_handles_even_and_odd_lengths() {
        assert_eq!(median(&mut [4.0, 1.0, 3.0]), 3.0);
        assert_eq!(median(&mut [4.0, 1.0, 3.0, 2.0]), 2.5);
    }

    #[test]
    fn reads_the_top_level_image_digest_from_values() {
        let values = r#"
image:
  repository: ghcr.io/iilish/grid-forge
  tag: abc
  digest: "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
proof:
  image:
    digest: "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
"#;
        let digest = image_digest_from_values(values).expect("digest");
        assert_eq!(
            digest,
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        );
    }

    #[test]
    fn rejects_short_digests() {
        assert!(!is_sha256("sha256:abc"));
        assert!(is_sha256(
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
    }
}
