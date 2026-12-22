use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use chrono::Utc;
use prost::Message;
use prost_types::Timestamp;
use serde_json::Value;

use super::check;
use crate::model::{Check, CheckError, CheckOutcome, Ctx, HttpResponse};

const RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);
const RECOVERY_POLL: Duration = Duration::from_millis(500);
const DEVICE_WINDOW: Duration = Duration::from_secs(5);
const AGE_WINDOW: Duration = Duration::from_secs(180);
const FRAGMENT_POLL: Duration = Duration::from_millis(250);
const ORDERING_COUNT: i64 = 1000;
const ORDERING_FINAL_POWER: i64 = 100 + (ORDERING_COUNT - 1);
const ORDERING_TIMEOUT: Duration = Duration::from_secs(60);
const ORDERING_POLL: Duration = Duration::from_millis(500);
const SENTINEL_ORG: &str = "00000000-0000-0000-0000-000000000001";
const BROKER_STOP_TIMEOUT: Duration = Duration::from_secs(60);
const BROKER_STOP_POLL: Duration = Duration::from_millis(500);
const STALE_DEVICE_AGE: i64 = 240;

pub(super) fn register(checks: &mut Vec<Check>) {
    checks.push(check!("P1-A1", p1_twenty_devices_update_within_5s));
    checks.push(check!(
        "P1-A2",
        p1_invalid_envelope_rejected_without_producing
    ));
    checks.push(check!("P1-A4", p1_dashboard_shows_last_seen_age));
    checks.push(check!("P1-A5", p1_one_device_always_uses_one_partition));
    checks.push(check!("P1-S1", p1_stalled_consumer_leaves_stale_values));
    checks.push(check!("P1-S2", p1_wrong_partition_key_reorders_a_device));
    checks.push(check!("P1-S3", p1_ingest_waits_for_broker_ack));
    checks.push(check!("P1-A3", p1_broker_down_returns_503));
    checks.push(check!(
        "P1-R1",
        p1_rollback_with_migration_keeps_phase0_green
    ));
}

fn p1_twenty_devices_update_within_5s(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    run_simulator(ctx, &["--devices", "20", "--count", "1"])?;

    let deadline = Instant::now() + DEVICE_WINDOW;
    loop {
        let fragment = ctx.get_path("/devices")?;
        let complete =
            (1..=20).all(|index| fragment.body.contains(&format!(">simulator-{index}<")));
        if fragment.status == 200 && complete {
            return Ok(CheckOutcome::Pass);
        }
        if Instant::now() >= deadline {
            return Err(CheckError::new(format!(
                "20 devices did not all appear on the dashboard within {DEVICE_WINDOW:?}: status {} ({})",
                fragment.status,
                fragment.preview()
            )));
        }
        std::thread::sleep(FRAGMENT_POLL);
    }
}

fn p1_invalid_envelope_rejected_without_producing(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    let stamp = Utc::now().timestamp_subsec_nanos();
    let schema_device = format!("prove-reject-{stamp}-a");
    let charset_device = format!("prove-reject-{stamp}-b");
    let control_device = format!("prove-reject-ctrl-{stamp}");

    let baseline = rejected_counter(ctx)?;

    let mut schema_envelope = envelope_for(&schema_device);
    schema_envelope.schema_ver = 2;
    let schema_response = post_envelope(ctx, &schema_envelope)?;
    if schema_response.status != 422 || !schema_response.body.contains("invalid-envelope") {
        return Err(CheckError::new(format!(
            "schema_ver 2 must be rejected: got {} ({})",
            schema_response.status,
            schema_response.preview()
        )));
    }

    let mut charset_envelope = envelope_for(&charset_device);
    charset_envelope.device_id = "bad device!".to_string();
    let charset_response = post_envelope(ctx, &charset_envelope)?;
    if charset_response.status != 422 || !charset_response.body.contains("invalid-envelope") {
        return Err(CheckError::new(format!(
            "invalid device_id must be rejected: got {} ({})",
            charset_response.status,
            charset_response.preview()
        )));
    }

    let after = rejected_counter(ctx)?;
    if after != baseline + 2 {
        return Err(CheckError::new(format!(
            "rejected counter expected {baseline} + 2, got {after}"
        )));
    }

    let control_envelope = envelope_for(&control_device);
    let control_response = post_envelope(ctx, &control_envelope)?;
    if control_response.status != 202 {
        return Err(CheckError::new(format!(
            "control event must be accepted, got {} ({})",
            control_response.status,
            control_response.preview()
        )));
    }

    let deadline = Instant::now() + AGE_WINDOW;
    loop {
        let page = ctx.get_path("/")?;
        if page.status == 200 {
            let rejected_visible = page.body.contains(&format!(">{schema_device}<"))
                || page.body.contains(&format!(">{charset_device}<"));
            if rejected_visible {
                return Err(CheckError::new(
                    "a rejected envelope reached the dashboard events table".to_string(),
                ));
            }
            if page.body.contains(&format!(">{control_device}<")) {
                return Ok(CheckOutcome::Pass);
            }
        }
        if Instant::now() >= deadline {
            return Err(CheckError::new(format!(
                "control event was not rendered within {AGE_WINDOW:?}: status {} ({})",
                page.status,
                page.preview()
            )));
        }
        std::thread::sleep(FRAGMENT_POLL);
    }
}

pub(super) fn envelope_for(device: &str) -> gridforge_contracts::Envelope {
    gridforge_contracts::Envelope {
        schema_ver: 1,
        org_id: SENTINEL_ORG.to_string(),
        device_id: device.to_string(),
        boot_count: 1,
        seq: 1,
        device_ts: Some(Timestamp {
            seconds: Utc::now().timestamp(),
            nanos: 0,
        }),
        payload: b"prove-reject".to_vec(),
        payload_type: "text/plain".to_string(),
        last_sent_seq: 0,
    }
}

pub(super) fn post_envelope(
    ctx: &Ctx,
    envelope: &gridforge_contracts::Envelope,
) -> Result<HttpResponse, CheckError> {
    ctx.post_bytes(
        "/ingest",
        &[
            ("Content-Type", "application/x-protobuf"),
            ("Accept", "application/json"),
        ],
        envelope.encode_to_vec(),
    )
}

fn rejected_counter(ctx: &Ctx) -> Result<i64, CheckError> {
    let metrics = ctx.get_path("/metrics")?;
    if metrics.status != 200 {
        return Err(CheckError::new(format!(
            "metrics endpoint returned {}: {}",
            metrics.status,
            metrics.preview()
        )));
    }
    let prefix = "ingest_requests_total{outcome=\"rejected\"} ";
    metrics
        .body
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .and_then(|value| value.trim().parse::<i64>().ok())
        .ok_or_else(|| {
            CheckError::new(format!(
                "rejected counter missing from metrics: {}",
                metrics.preview()
            ))
        })
}

fn p1_broker_down_returns_503(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    let mut guard = BrokerGuard::new(ctx)?;
    guard.stop()?;

    let response = post_ingest(ctx)?;
    if response.status != 503 {
        return Err(CheckError::new(format!(
            "broker down: expected 503, got {} ({})",
            response.status,
            response.preview()
        )));
    }
    if !response.body.contains("broker-unavailable") {
        return Err(CheckError::new(format!(
            "broker down: 503 body is not the broker-unavailable problem: {}",
            response.preview()
        )));
    }

    guard.start()?;
    wait_until_ingest_recovers(ctx)?;
    Ok(CheckOutcome::Pass)
}

fn p1_dashboard_shows_last_seen_age(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    let device = format!("prove-age-{}", Utc::now().timestamp_subsec_nanos());
    let envelope = gridforge_contracts::Envelope {
        schema_ver: 1,
        org_id: SENTINEL_ORG.to_string(),
        device_id: device.clone(),
        boot_count: 1,
        seq: 1,
        device_ts: Some(Timestamp {
            seconds: Utc::now().timestamp() - 120,
            nanos: 0,
        }),
        payload: b"prove-age".to_vec(),
        payload_type: "text/plain".to_string(),
        last_sent_seq: 0,
    };
    let response = ctx.post_bytes(
        "/ingest",
        &[
            ("Content-Type", "application/x-protobuf"),
            ("Accept", "application/json"),
        ],
        envelope.encode_to_vec(),
    )?;
    if response.status != 202 {
        return Err(CheckError::new(format!(
            "expected 202 for the age probe, got {} ({})",
            response.status,
            response.preview()
        )));
    }

    let deadline = Instant::now() + AGE_WINDOW;
    loop {
        let fragment = ctx.get_path("/devices")?;
        let row = fragment
            .body
            .lines()
            .find(|line| line.contains(&format!(">{device}<")));
        if let Some(row) = row {
            let age_matches = [
                "2 minutes ago",
                "3 minutes ago",
                "4 minutes ago",
                "5 minutes ago",
            ]
            .iter()
            .any(|age| row.contains(age));
            if age_matches {
                return Ok(CheckOutcome::Pass);
            }
            return Err(CheckError::new(format!(
                "device row rendered but its age does not match the two-minute-old device_ts: {row}"
            )));
        }
        if Instant::now() >= deadline {
            return Err(CheckError::new(format!(
                "device age row was not rendered within {AGE_WINDOW:?}: status {} ({})",
                fragment.status,
                fragment.preview()
            )));
        }
        std::thread::sleep(FRAGMENT_POLL);
    }
}

fn p1_one_device_always_uses_one_partition(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    single_device_consumes_in_order(ctx)
}

fn p1_stalled_consumer_leaves_stale_values(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    let device = format!("prove-stale-{}", Utc::now().timestamp_subsec_nanos());
    let mut envelope = envelope_for(&device);
    envelope.device_ts = Some(Timestamp {
        seconds: Utc::now().timestamp() - STALE_DEVICE_AGE,
        nanos: 0,
    });

    let response = post_envelope(ctx, &envelope)?;
    if response.status != 202 {
        return Err(CheckError(format!(
            "expected 202 posting the stale probe, got {} {}",
            response.status,
            response.preview()
        )));
    }

    let marker = " <span class=\"stale\">stale</span>";
    let deadline = Instant::now() + AGE_WINDOW;
    loop {
        let fragment = ctx.get_path("/devices")?;
        if fragment.status == 200 {
            for line in fragment.body.lines() {
                if line.contains(&format!(">{device}<")) {
                    if !line.contains(marker) {
                        return Err(CheckError(format!(
                            "device row rendered without the stale marker: {}",
                            line.trim()
                        )));
                    }
                    let metrics = ctx.get_path("/metrics")?;
                    if metrics.status != 200 {
                        return Err(CheckError(format!(
                            "expected 200 from /metrics, got {}",
                            metrics.status
                        )));
                    }
                    let age = metrics
                        .body
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("device_last_seen_age_seconds ")
                                .and_then(|rest| rest.trim().parse::<f64>().ok())
                        })
                        .ok_or_else(|| {
                            CheckError(
                                "metrics endpoint is missing the device staleness gauges"
                                    .to_string(),
                            )
                        })?;
                    let stale = metrics
                        .body
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("devices_stale ")
                                .and_then(|rest| rest.trim().parse::<i64>().ok())
                        })
                        .ok_or_else(|| {
                            CheckError(
                                "metrics endpoint is missing the device staleness gauges"
                                    .to_string(),
                            )
                        })?;
                    if age < STALE_DEVICE_AGE as f64 {
                        return Err(CheckError(format!(
                            "device_last_seen_age_seconds is {age}; expected at least \
                             {STALE_DEVICE_AGE}"
                        )));
                    }
                    if stale < 1 {
                        return Err(CheckError(format!(
                            "devices_stale is {stale}; expected at least 1"
                        )));
                    }
                    return Ok(CheckOutcome::Pass);
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(CheckError(format!(
                "device {device} did not appear in the fragment within the window"
            )));
        }
        sleep(FRAGMENT_POLL);
    }
}

fn p1_wrong_partition_key_reorders_a_device(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    single_device_consumes_in_order(ctx)
}

fn single_device_consumes_in_order(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    let device = format!("prove-order-{}", Utc::now().timestamp_subsec_nanos());
    run_simulator(
        ctx,
        &[
            "--device-id",
            device.as_str(),
            "--count",
            &ORDERING_COUNT.to_string(),
        ],
    )?;

    let deadline = Instant::now() + ORDERING_TIMEOUT;
    loop {
        let fragment = ctx.get_path("/devices")?;
        if fragment.status == 200
            && fragment.body.contains(&format!(">{device}<"))
            && fragment.body.contains(&format!(">{ORDERING_FINAL_POWER}<"))
        {
            return Ok(CheckOutcome::Pass);
        }
        if Instant::now() >= deadline {
            return Err(CheckError::new(format!(
                "final power {ORDERING_FINAL_POWER} for {device} never appeared within {ORDERING_TIMEOUT:?}: status {} ({})",
                fragment.status,
                fragment.preview()
            )));
        }
        std::thread::sleep(ORDERING_POLL);
    }
}

fn p1_ingest_waits_for_broker_ack(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    let mut guard = BrokerGuard::new(ctx)?;
    guard.stop()?;

    let started = Instant::now();
    let response = post_ingest(ctx)?;
    let elapsed = started.elapsed();

    if response.status == 202 {
        return Err(CheckError::new(format!(
            "broker down: 202 returned in {elapsed:?}; the broker ack was not awaited"
        )));
    }
    if response.status != 503 {
        return Err(CheckError::new(format!(
            "broker down: expected 503, got {} ({})",
            response.status,
            response.preview()
        )));
    }
    Ok(CheckOutcome::Pass)
}

pub(super) fn p1_rollback_with_migration_keeps_phase0_green(
    ctx: &Ctx,
) -> Result<CheckOutcome, CheckError> {
    if crate::target::kube_namespace(ctx).is_none() {
        return Ok(CheckOutcome::Pending(
            "needs the rollback drill across the Phase 1 migration; operator-run (just drill-rollback)"
                .to_string(),
        ));
    }

    let repository = super::p0::github_repo(ctx)?;
    let url = format!(
        "https://raw.githubusercontent.com/{repository}/deploy/prove/evidence/rollback.json"
    );
    let response = super::p0::github_get(ctx, &url, super::p0::github_token(ctx))?;
    if response.status == 404 {
        return Ok(CheckOutcome::Pending(
            "no rollback evidence found on the deploy branch".to_string(),
        ));
    }
    if response.status != 200 {
        return Err(CheckError(format!(
            "GET {url} returned {} ({})",
            response.status,
            response.preview()
        )));
    }

    let evidence: Value = serde_json::from_str(&response.body)
        .map_err(|error| CheckError(format!("rollback evidence is not JSON: {error}")))?;
    let from_digest = evidence
        .get("from_digest")
        .and_then(Value::as_str)
        .ok_or_else(|| CheckError("rollback evidence has no from_digest".to_string()))?;
    let to_digest = evidence
        .get("to_digest")
        .and_then(Value::as_str)
        .ok_or_else(|| CheckError("rollback evidence has no to_digest".to_string()))?;
    if !super::p0::is_sha256(from_digest) || !super::p0::is_sha256(to_digest) {
        return Err(CheckError(
            "rollback evidence digests must be full sha256 digests".to_string(),
        ));
    }
    if from_digest == to_digest {
        return Err(CheckError(
            "rollback evidence from_digest and to_digest are identical".to_string(),
        ));
    }

    let deployment = crate::target::deployment_name(ctx);
    let staging_digest =
        crate::target::deployment_annotation(ctx, deployment, "gridforge.io/image-digest")?;
    if to_digest != staging_digest {
        return Ok(CheckOutcome::Pending(
            "evidence predates the current staging digest; re-run the drill (just drill-rollback --previous)"
                .to_string(),
        ));
    }

    let started_at = evidence
        .get("started_at")
        .and_then(Value::as_str)
        .ok_or_else(|| CheckError("rollback evidence has no started_at".to_string()))?;
    let finished_at = evidence
        .get("finished_at")
        .and_then(Value::as_str)
        .ok_or_else(|| CheckError("rollback evidence has no finished_at".to_string()))?;
    let started_at = super::p0::parse_utc(started_at, "rollback started_at")?;
    let finished_at = super::p0::parse_utc(finished_at, "rollback finished_at")?;
    if finished_at < started_at {
        return Err(CheckError(
            "rollback evidence finished_at is before started_at".to_string(),
        ));
    }
    let seconds = evidence
        .get("seconds")
        .and_then(Value::as_i64)
        .ok_or_else(|| CheckError("rollback evidence has no seconds".to_string()))?;
    let elapsed = (finished_at - started_at).num_seconds();
    if seconds < 0 || (seconds - elapsed).abs() > 2 {
        return Err(CheckError(
            "rollback evidence seconds disagree with the recorded timestamps".to_string(),
        ));
    }

    let build_sha =
        crate::target::deployment_annotation(ctx, deployment, "gridforge.io/build-sha")?;
    let statuses = super::p0::github_json(
        ctx,
        &statuses_url(super::p0::github_api_url(ctx), repository, &build_sha),
    )?;
    let phase0_state = statuses
        .as_array()
        .and_then(|entries| {
            entries.iter().find_map(|entry| {
                let context = entry.get("context").and_then(Value::as_str)?;
                if context == "prove/staging" {
                    entry.get("state").and_then(Value::as_str)
                } else {
                    None
                }
            })
        })
        .unwrap_or("missing");
    if phase0_state != "success" {
        return Ok(CheckOutcome::Pending(format!(
            "prove/staging is {phase0_state} on the current build; re-run just proof-rerun"
        )));
    }

    super::p0::record_metric(ctx, "rollback_s", seconds as f64)?;
    Ok(CheckOutcome::Pass)
}

fn post_ingest(ctx: &Ctx) -> Result<HttpResponse, CheckError> {
    let envelope = gridforge_contracts::Envelope {
        schema_ver: 1,
        org_id: SENTINEL_ORG.to_string(),
        device_id: format!("prove-{}", Utc::now().timestamp_subsec_nanos()),
        boot_count: 1,
        seq: 1,
        device_ts: Some(prost_types::Timestamp {
            seconds: Utc::now().timestamp(),
            nanos: 0,
        }),
        payload: b"prove-broker-probe".to_vec(),
        payload_type: "application/octet-stream".to_string(),
        last_sent_seq: 0,
    };
    let body = envelope.encode_to_vec();
    ctx.post_bytes(
        "/ingest",
        &[
            ("Content-Type", "application/x-protobuf"),
            ("Accept", "application/json"),
        ],
        body,
    )
}

pub(super) fn run_simulator(ctx: &Ctx, extra_args: &[&str]) -> Result<(), CheckError> {
    let url = ctx.base_url().to_string();
    let output = if let Some(bin) = ctx
        .get("GRIDFORGE_SIM_BIN")
        .filter(|value| !value.is_empty())
    {
        Command::new(bin)
            .arg("--url")
            .arg(&url)
            .args(extra_args)
            .output()
    } else {
        Command::new("cargo")
            .args(["run", "-p", "gridforge-simulator", "--quiet", "--"])
            .arg("--url")
            .arg(&url)
            .args(extra_args)
            .output()
    };
    let output =
        output.map_err(|error| CheckError::new(format!("failed to run the simulator: {error}")))?;
    if !output.status.success() {
        return Err(CheckError::new(format!(
            "simulator failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

fn wait_until_ingest_recovers(ctx: &Ctx) -> Result<(), CheckError> {
    let deadline = Instant::now() + RECOVERY_TIMEOUT;
    loop {
        let response = post_ingest(ctx)?;
        if response.status == 202 {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(CheckError::new(format!(
                "broker restarted but ingest never recovered within {RECOVERY_TIMEOUT:?}: {} ({})",
                response.status,
                response.preview()
            )));
        }
        std::thread::sleep(RECOVERY_POLL);
    }
}

enum BrokerHandle {
    Container(String),
    StatefulSet { namespace: String, name: String },
}

struct BrokerGuard {
    handle: BrokerHandle,
    restored: bool,
}

impl BrokerGuard {
    fn new(ctx: &Ctx) -> Result<Self, CheckError> {
        if let Some(container) = ctx.get("PROVE_BROKER_CONTAINER").filter(|v| !v.is_empty()) {
            return Ok(Self {
                handle: BrokerHandle::Container(container.to_string()),
                restored: false,
            });
        }
        if crate::target::kube_namespace(ctx).is_some() {
            return Ok(Self {
                handle: BrokerHandle::StatefulSet {
                    namespace: crate::target::kube_namespace(ctx)
                        .unwrap_or("staging")
                        .to_string(),
                    name: ctx
                        .get("PROVE_BROKER_STATEFULSET")
                        .filter(|v| !v.is_empty())
                        .unwrap_or("redpanda")
                        .to_string(),
                },
                restored: false,
            });
        }
        Err(CheckError::new(
            "no broker to control: set PROVE_BROKER_CONTAINER (local docker) or run against a cluster"
                .to_string(),
        ))
    }

    fn stop(&mut self) -> Result<(), CheckError> {
        match &self.handle {
            BrokerHandle::Container(container) => {
                run_status("docker", &["stop", container])?;
            }
            BrokerHandle::StatefulSet { namespace, name } => {
                run_status(
                    "kubectl",
                    &[
                        "-n",
                        namespace,
                        "scale",
                        "statefulset",
                        name,
                        "--replicas=0",
                    ],
                )?;
                kill_pod(namespace, name)?;
            }
        }
        Ok(())
    }

    fn start(&mut self) -> Result<(), CheckError> {
        match &self.handle {
            BrokerHandle::Container(container) => {
                run_status("docker", &["start", container])?;
            }
            BrokerHandle::StatefulSet { namespace, name } => {
                run_status(
                    "kubectl",
                    &[
                        "-n",
                        namespace,
                        "scale",
                        "statefulset",
                        name,
                        "--replicas=1",
                    ],
                )?;
            }
        }
        self.restored = true;
        Ok(())
    }
}

impl Drop for BrokerGuard {
    fn drop(&mut self) {
        if !self.restored {
            let _ = self.start();
        }
    }
}

fn run_status(program: &str, args: &[&str]) -> Result<(), CheckError> {
    let status = Command::new(program)
        .args(args)
        .status()
        .map_err(|error| CheckError::new(format!("{program} {}: {error}", args.join(" "))))?;
    if !status.success() {
        return Err(CheckError::new(format!(
            "{program} {} failed with {status}",
            args.join(" ")
        )));
    }
    Ok(())
}

fn kill_pod(namespace: &str, statefulset: &str) -> Result<(), CheckError> {
    let pod = format!("{statefulset}-0");
    let deadline = Instant::now() + BROKER_STOP_TIMEOUT;
    let mut confirmed_gone = 0u8;
    let mut last_scale_error = String::new();
    let mut last_delete_error = String::new();
    let mut pod_state = String::new();
    loop {
        if let Ok(output) = Command::new("kubectl")
            .args([
                "-n",
                namespace,
                "scale",
                "statefulset",
                statefulset,
                "--replicas=0",
            ])
            .output()
            && !output.status.success()
        {
            last_scale_error = String::from_utf8_lossy(&output.stderr).trim().to_string();
        }
        if let Ok(output) = Command::new("kubectl")
            .args([
                "-n",
                namespace,
                "delete",
                "pod",
                &pod,
                "--grace-period=0",
                "--force",
            ])
            .output()
            && !output.status.success()
        {
            last_delete_error = String::from_utf8_lossy(&output.stderr).trim().to_string();
        }
        let output = Command::new("kubectl")
            .args(["-n", namespace, "get", "pod", &pod, "-o", "name"])
            .output()
            .map_err(|error| CheckError::new(format!("kubectl get pod {pod}: {error}")))?;
        if output.status.success() {
            confirmed_gone = 0;
            if let Ok(state) = Command::new("kubectl")
                .args([
                    "-n",
                    namespace,
                    "get",
                    "pod",
                    &pod,
                    "-o",
                    "jsonpath={.status.phase} {.metadata.deletionTimestamp}",
                ])
                .output()
            {
                pod_state = String::from_utf8_lossy(&state.stdout).trim().to_string();
            }
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("not found") || stderr.contains("NotFound") {
                confirmed_gone += 1;
                if confirmed_gone >= 2 {
                    return Ok(());
                }
            } else {
                return Err(CheckError::new(format!(
                    "kubectl get pod {pod} failed: {}",
                    stderr.trim()
                )));
            }
        }
        if Instant::now() >= deadline {
            return Err(CheckError::new(format!(
                "timed out killing pod {pod} after scaling {namespace} to zero; state={pod_state:?} scale_error={last_scale_error:?} delete_error={last_delete_error:?}"
            )));
        }
        std::thread::sleep(BROKER_STOP_POLL);
    }
}

fn statuses_url(api_url: &str, repository: &str, build_sha: &str) -> String {
    format!("{api_url}/repos/{repository}/commits/{build_sha}/statuses")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_url_includes_the_api_base() {
        let url = statuses_url("https://api.github.com", "iilish/grid-forge", "abc123");
        assert_eq!(
            url,
            "https://api.github.com/repos/iilish/grid-forge/commits/abc123/statuses"
        );
    }
}
