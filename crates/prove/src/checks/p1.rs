use std::process::Command;
use std::time::{Duration, Instant};

use chrono::Utc;
use prost::Message;

use super::check;
use crate::model::{Check, CheckError, CheckOutcome, Ctx, HttpResponse};

const ACK_WAIT_FLOOR: Duration = Duration::from_secs(2);
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(30);
const RECOVERY_POLL: Duration = Duration::from_millis(500);

pub(super) fn register(checks: &mut Vec<Check>) {
    checks.push(check!("P1-A1", p1_twenty_devices_update_within_5s));
    checks.push(check!(
        "P1-A2",
        p1_invalid_envelope_rejected_without_producing
    ));
    checks.push(check!("P1-A3", p1_broker_down_returns_503));
    checks.push(check!("P1-A4", p1_dashboard_shows_last_seen_age));
    checks.push(check!("P1-A5", p1_one_device_always_uses_one_partition));
    checks.push(check!("P1-S1", p1_stalled_consumer_leaves_stale_values));
    checks.push(check!("P1-S2", p1_wrong_partition_key_reorders_a_device));
    checks.push(check!("P1-S3", p1_ingest_waits_for_broker_ack));
    checks.push(check!(
        "P1-R1",
        p1_rollback_with_migration_keeps_phase0_green
    ));
}

fn p1_twenty_devices_update_within_5s(_ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    Ok(CheckOutcome::Pending(
        "needs simulator multi-device mode and the HTMX device table (later Phase 1 PRs)"
            .to_string(),
    ))
}

fn p1_invalid_envelope_rejected_without_producing(_ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    Ok(CheckOutcome::Pending(
        "needs the ingest outcome counters and a topic-inspection helper (later Phase 1 PR)"
            .to_string(),
    ))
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

fn p1_dashboard_shows_last_seen_age(_ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    Ok(CheckOutcome::Pending(
        "needs the HTMX device table fragment (dashboard PR)".to_string(),
    ))
}

fn p1_one_device_always_uses_one_partition(_ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    Ok(CheckOutcome::Pending(
        "needs topic partition inspection from the proof environment (later Phase 1 PR)"
            .to_string(),
    ))
}

fn p1_stalled_consumer_leaves_stale_values(_ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    Ok(CheckOutcome::Pending(
        "needs the device table and a way to stall the processor (dashboard PR)".to_string(),
    ))
}

fn p1_wrong_partition_key_reorders_a_device(_ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    Ok(CheckOutcome::Pending(
        "needs partition inspection from the proof environment (later Phase 1 PR)".to_string(),
    ))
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
    if elapsed < ACK_WAIT_FLOOR {
        return Err(CheckError::new(format!(
            "broker down: responded in {elapsed:?} without a broker ack; success would have been premature"
        )));
    }
    Ok(CheckOutcome::Pass)
}

fn p1_rollback_with_migration_keeps_phase0_green(_ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    Ok(CheckOutcome::Pending(
        "needs the rollback drill against the Phase 1 migration; operator-run (just drill-rollback)"
            .to_string(),
    ))
}

fn post_ingest(ctx: &Ctx) -> Result<HttpResponse, CheckError> {
    let envelope = gridforge_contracts::Envelope {
        schema_ver: 1,
        org_id: "00000000-0000-0000-0000-000000000001".to_string(),
        device_id: format!("prove-{}", Utc::now().timestamp_subsec_nanos()),
        boot_count: 1,
        seq: 1,
        device_ts: Some(prost_types::Timestamp {
            seconds: Utc::now().timestamp(),
            nanos: 0,
        }),
        payload: b"prove-broker-probe".to_vec(),
        payload_type: "application/octet-stream".to_string(),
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
        if kube_namespace(ctx).is_some() {
            return Ok(Self {
                handle: BrokerHandle::StatefulSet {
                    namespace: kube_namespace(ctx).unwrap_or("staging").to_string(),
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

fn kube_namespace(ctx: &Ctx) -> Option<&str> {
    ctx.get("KUBE_NAMESPACE").filter(|v| !v.is_empty())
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
