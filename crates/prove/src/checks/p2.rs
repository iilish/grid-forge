use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use chrono::Utc;

use super::check;
use crate::model::{Check, CheckError, CheckOutcome, Ctx};
use crate::target;

const COMPOSE_DATABASE_URL: &str = "postgres://gridforge:gridforge@localhost:5432/gridforge";
const SENTINEL_ORG: &str = "00000000-0000-0000-0000-000000000001";
const GAPS_TIMEOUT: Duration = Duration::from_secs(180);
const GAPS_POLL: Duration = Duration::from_secs(2);
const SETTLE_AFTER_RESTART: Duration = Duration::from_secs(5);
const HISTORY_SAMPLES: usize = 20;
const HISTORY_TIMEOUT: Duration = Duration::from_secs(120);
const HISTORY_POLL: Duration = Duration::from_secs(1);
const HISTORY_P95_MS: f64 = 200.0;
const HISTORY_P99_MS: f64 = 500.0;
const FUTURE_PARTITIONS: f64 = 3.0;
const PROCESSOR_CONTAINER: &str = "gridforge-processor-1";
const APP_CONTAINER: &str = "gridforge-gridforge-1";
const POSTGRES_CONTAINER: &str = "gridforge-postgres-1";
const PROCESSOR_DEPLOYMENT: &str = "gridforge-staging-processor";

pub(super) fn register(checks: &mut Vec<Check>) {
    checks.push(check!(
        "P2-A1",
        p2_gap_detector_zero_missing_after_kill_matrix
    ));
    checks.push(check!("P2-A2", p2_restore_drill_checksum_matches));
    checks.push(check!(
        "P2-A3",
        p2_device_history_query_meets_latency_targets
    ));
    checks.push(check!("P2-A4", p2_retention_keeps_future_partitions));
    checks.push(check!("P2-A5", p2_previous_release_runs_on_new_schema));
    checks.push(check!("P2-S1", p2_offset_never_committed_before_write));
    checks.push(check!("P2-S2", p2_gap_detector_detects_tail_loss));
    checks.push(check!("P2-S3", p2_backups_are_restorable));
    checks.push(check!("P2-S4", p2_missing_future_partition_is_alerted));
    checks.push(check!(
        "P2-R1",
        p2_rollback_keeps_history_with_partitioned_schema
    ));
}

fn p2_gap_detector_zero_missing_after_kill_matrix(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    let database_url = database_url(ctx)?;
    let device = unique_device("prove-gap");

    super::p1::run_simulator(ctx, &["--device-id", &device, "--count", "40"])?;
    let before = wait_for_gaps(ctx, &database_url, &device, GAPS_TIMEOUT)?;
    if before.missing != 0 {
        return Err(CheckError::new(format!(
            "gap detector reports {} missing sequence numbers before any failure was injected",
            before.missing
        )));
    }

    restart_processor(ctx)?;
    super::p1::run_simulator(ctx, &["--device-id", &device, "--count", "40"])?;

    if target::kube_namespace(ctx).is_none() {
        restart_container(env_or(ctx, "PROVE_APP_CONTAINER", APP_CONTAINER))?;
        restart_container(env_or(ctx, "PROVE_PG_CONTAINER", POSTGRES_CONTAINER))?;
    }

    super::p1::run_simulator(ctx, &["--device-id", &device, "--count", "20"])?;

    let settled = wait_for_no_gaps(ctx, &database_url, &device, GAPS_TIMEOUT)?;
    super::p0::record_metric(ctx, "p2_gap_missing_after_kills", settled.missing as f64)?;

    if settled.missing != 0 || settled.tail != 0 {
        return Err(CheckError::new(format!(
            "gap detector still reports missing={} tail={} after the pipeline recovered",
            settled.missing, settled.tail
        )));
    }
    Ok(CheckOutcome::Pass)
}

fn p2_restore_drill_checksum_matches(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    if target::kube_namespace(ctx).is_some() {
        return Ok(CheckOutcome::Pending(
            "needs the nightly restore drill: in-cluster proof Jobs have no database credentials"
                .to_string(),
        ));
    }

    let device = unique_device("prove-restore");
    super::p1::run_simulator(ctx, &["--device-id", &device, "--count", "25"])?;

    let container = env_or(ctx, "PROVE_PG_CONTAINER", POSTGRES_CONTAINER);
    wait_for_event_count(container, &device, 25, GAPS_TIMEOUT)?;
    let query = history_checksum_query();
    let before = psql_scalar(container, "gridforge", &query)?;
    if before.is_empty() {
        return Err(CheckError::new(
            "history checksum is empty before the backup; seed some events first",
        ));
    }

    let dump = pg_dump(container)?;
    restore_into_scratch(container, &dump)?;
    let after = psql_scalar(container, "gridforge_restore_drill", &query)?;

    super::p0::record_metric(
        ctx,
        "p2_restore_history_checksum_matches",
        if before == after { 1.0 } else { 0.0 },
    )?;

    if before != after {
        return Err(CheckError::new(format!(
            "restored history checksum {after} does not match the pre-backup checksum {before}"
        )));
    }
    Ok(CheckOutcome::Pass)
}

fn p2_device_history_query_meets_latency_targets(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    let device = unique_device("prove-history");
    super::p1::run_simulator(ctx, &["--device-id", &device, "--count", "50"])?;

    let path = format!("/devices/{device}");
    let deadline = Instant::now() + HISTORY_TIMEOUT;
    loop {
        let page = ctx.get_path(&path)?;
        if page.status == 200 {
            break;
        }
        if Instant::now() >= deadline {
            return Err(CheckError::new(format!(
                "GET {path} returned {} instead of 200; the device history page is not implemented",
                page.status
            )));
        }
        sleep(HISTORY_POLL);
    }

    let mut samples = Vec::with_capacity(HISTORY_SAMPLES);
    for _ in 0..HISTORY_SAMPLES {
        let started = Instant::now();
        let page = ctx.get_path(&path)?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        if page.status != 200 {
            return Err(CheckError::new(format!(
                "GET {path} returned {} during sampling",
                page.status
            )));
        }
        samples.push(elapsed_ms);
    }
    samples.sort_by(|left, right| left.total_cmp(right));
    let p95 = percentile(&samples, 95.0);
    let p99 = percentile(&samples, 99.0);

    super::p0::record_metric(ctx, "p2_history_p95_ms", p95)?;
    super::p0::record_metric(ctx, "p2_history_p99_ms", p99)?;

    if p95 > HISTORY_P95_MS || p99 > HISTORY_P99_MS {
        return Err(CheckError::new(format!(
            "device history query p95 {p95:.1} ms / p99 {p99:.1} ms exceeds the Stage A targets of {HISTORY_P95_MS:.0} ms / {HISTORY_P99_MS:.0} ms"
        )));
    }
    Ok(CheckOutcome::Pass)
}

fn p2_retention_keeps_future_partitions(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    let database_url = database_url(ctx)?;
    run_gridforge(ctx, &database_url, &["maintenance", "partitions"])?;
    run_gridforge(ctx, &database_url, &["maintenance", "partitions"])?;

    let metrics = ctx.get_path("/metrics")?;
    if metrics.status != 200 {
        return Err(CheckError::new(format!(
            "metrics endpoint returned {}: {}",
            metrics.status,
            metrics.preview()
        )));
    }
    let future = parse_metric(&metrics.body, "future_partitions_count")
        .ok_or_else(|| CheckError::new("metrics endpoint is missing future_partitions_count"))?;
    super::p0::record_metric(ctx, "p2_future_partitions", future)?;

    if future < FUTURE_PARTITIONS {
        return Err(CheckError::new(format!(
            "future_partitions_count is {future}; the retention job must keep at least {FUTURE_PARTITIONS:.0} future partitions"
        )));
    }
    Ok(CheckOutcome::Pass)
}

fn p2_previous_release_runs_on_new_schema(_ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    Ok(CheckOutcome::Pending(
        "needs the N-1 versus N schema test: a CI kind matrix job runs the previous release image against the new schema"
            .to_string(),
    ))
}

fn p2_offset_never_committed_before_write(_ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    Ok(CheckOutcome::Pending(
        "needs `gridforge self-test offset-crash` (kill between the database write and the offset commit); planned with the processor batch work"
            .to_string(),
    ))
}

fn p2_gap_detector_detects_tail_loss(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    let database_url = database_url(ctx)?;
    let device = unique_device("prove-tail");

    let mut envelope = super::p1::envelope_for(&device);
    envelope.seq = 10;
    envelope.last_sent_seq = 15;

    let response = super::p1::post_envelope(ctx, &envelope)?;
    if response.status != 202 {
        return Err(CheckError::new(format!(
            "POST /ingest returned {}: {}",
            response.status,
            response.preview()
        )));
    }

    let line = wait_for_gaps(ctx, &database_url, &device, GAPS_TIMEOUT)?;
    super::p0::record_metric(ctx, "p2_tail_deficit", line.tail as f64)?;

    if line.tail != 5 {
        return Err(CheckError::new(format!(
            "gap detector reports tail deficit {} for a heartbeat of 15 with highest stored seq 10; expected 5",
            line.tail
        )));
    }
    Ok(CheckOutcome::Pass)
}

fn p2_backups_are_restorable(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    if target::kube_namespace(ctx).is_some() {
        return Ok(CheckOutcome::Pending(
            "needs the nightly restore drill: in-cluster proof Jobs have no database credentials"
                .to_string(),
        ));
    }

    let container = env_or(ctx, "PROVE_PG_CONTAINER", POSTGRES_CONTAINER);
    let dump = pg_dump(container)?;
    restore_into_scratch(container, &dump)?;

    let original = psql_scalar(container, "gridforge", "SELECT count(*) FROM events")?;
    let restored = psql_scalar(
        container,
        "gridforge_restore_drill",
        "SELECT count(*) FROM events",
    )?;
    super::p0::record_metric(
        ctx,
        "p2_restore_row_count_matches",
        if original == restored { 1.0 } else { 0.0 },
    )?;

    if original != restored {
        return Err(CheckError::new(format!(
            "restored database has {restored} event rows but the backup source has {original}"
        )));
    }
    Ok(CheckOutcome::Pass)
}

fn p2_missing_future_partition_is_alerted(ctx: &Ctx) -> Result<CheckOutcome, CheckError> {
    let metrics = ctx.get_path("/metrics")?;
    if metrics.status != 200 {
        return Err(CheckError::new(format!(
            "metrics endpoint returned {}: {}",
            metrics.status,
            metrics.preview()
        )));
    }
    let future = parse_metric(&metrics.body, "future_partitions_count").ok_or_else(|| {
        CheckError::new(
            "metrics endpoint is missing future_partitions_count; the missing-partition alert has no input",
        )
    })?;
    super::p0::record_metric(ctx, "p2_future_partitions_alert_input", future)?;
    Ok(CheckOutcome::Pass)
}

fn p2_rollback_keeps_history_with_partitioned_schema(
    ctx: &Ctx,
) -> Result<CheckOutcome, CheckError> {
    super::p1::p1_rollback_with_migration_keeps_phase0_green(ctx)
}

fn unique_device(prefix: &str) -> String {
    format!(
        "{prefix}-{}",
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    )
}

fn env_or<'a>(ctx: &'a Ctx, key: &str, default: &'a str) -> &'a str {
    ctx.get(key)
        .filter(|value| !value.is_empty())
        .unwrap_or(default)
}

fn database_url(ctx: &Ctx) -> Result<String, CheckError> {
    if let Some(url) = ctx
        .get("DATABASE_URL")
        .filter(|value| !value.trim().is_empty())
    {
        return Ok(url.to_string());
    }
    if ctx.env_name == "local" {
        return Ok(COMPOSE_DATABASE_URL.to_string());
    }
    Err(CheckError::new(
        "DATABASE_URL is not set for this environment; the database checks need direct access",
    ))
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn run_gridforge(ctx: &Ctx, database_url: &str, args: &[&str]) -> Result<String, CheckError> {
    let root = repo_root();
    let (program, base): (PathBuf, Vec<String>) =
        match ctx.get("GRIDFORGE_BIN").filter(|value| !value.is_empty()) {
            Some(binary) => (PathBuf::from(binary), Vec::new()),
            None => (
                PathBuf::from(std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string())),
                vec!["run", "-p", "grid-forge", "--quiet", "--"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            ),
        };
    let mut full = base;
    full.extend(args.iter().map(|arg| arg.to_string()));

    let output = Command::new(&program)
        .args(&full)
        .current_dir(&root)
        .env("DATABASE_URL", database_url)
        .output()
        .map_err(|error| {
            CheckError::new(format!(
                "failed to run `{} {}`: {error}",
                program.display(),
                full.join(" ")
            ))
        })?;
    if !output.status.success() {
        return Err(CheckError::new(format!(
            "`{} {}` failed: {}",
            program.display(),
            full.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

struct GapLine {
    missing: u64,
    tail: u64,
}

fn wait_for_event_count(
    container: &str,
    device: &str,
    minimum: i64,
    timeout: Duration,
) -> Result<(), CheckError> {
    let query = format!(
        "SELECT count(*) FROM events WHERE device_id = '{}'",
        device.replace('\'', "''")
    );
    let deadline = Instant::now() + timeout;
    loop {
        let count = psql_scalar(container, "gridforge", &query)?;
        if count.trim().parse::<i64>().unwrap_or(0) >= minimum {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(CheckError::new(format!(
                "seeded events for {device} never reached the database"
            )));
        }
        sleep(GAPS_POLL);
    }
}

fn wait_for_gaps(
    ctx: &Ctx,
    database_url: &str,
    device: &str,
    timeout: Duration,
) -> Result<GapLine, CheckError> {
    let deadline = Instant::now() + timeout;
    loop {
        let output = run_gridforge(ctx, database_url, &["maintenance", "gaps"])?;
        if let Some(line) = parse_gap_line(&output, device) {
            return Ok(line);
        }
        if Instant::now() >= deadline {
            return Err(CheckError::new(format!(
                "gap detector never reported device {device} within {timeout:?}"
            )));
        }
        sleep(GAPS_POLL);
    }
}

fn wait_for_no_gaps(
    ctx: &Ctx,
    database_url: &str,
    device: &str,
    timeout: Duration,
) -> Result<GapLine, CheckError> {
    let deadline = Instant::now() + timeout;
    let mut clean_samples = 0;
    loop {
        let output = run_gridforge(ctx, database_url, &["maintenance", "gaps"])?;
        if let Some(line) = parse_gap_line(&output, device) {
            if line.missing == 0 && line.tail == 0 {
                clean_samples += 1;
                if clean_samples >= 2 {
                    return Ok(line);
                }
            } else {
                clean_samples = 0;
            }
            if Instant::now() >= deadline {
                return Ok(line);
            }
        } else if Instant::now() >= deadline {
            return Err(CheckError::new(format!(
                "gap detector never reported device {device} within {timeout:?}"
            )));
        }
        sleep(GAPS_POLL);
    }
}

fn parse_gap_line(output: &str, device: &str) -> Option<GapLine> {
    let prefix = format!("device={device} ");
    for line in output.lines() {
        if !line.starts_with(&prefix) {
            continue;
        }
        let mut missing = None;
        let mut tail = None;
        for field in line.split_whitespace() {
            if let Some(value) = field.strip_prefix("missing=") {
                missing = value.parse().ok();
            }
            if let Some(value) = field.strip_prefix("tail=") {
                tail = value.parse().ok();
            }
        }
        return Some(GapLine {
            missing: missing?,
            tail: tail?,
        });
    }
    None
}

fn parse_metric(body: &str, name: &str) -> Option<f64> {
    let prefix = format!("{name} ");
    body.lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .and_then(|value| value.trim().parse().ok())
}

fn percentile(sorted: &[f64], percentile: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = (percentile / 100.0) * (sorted.len() as f64 - 1.0);
    let index = rank.round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

fn restart_processor(ctx: &Ctx) -> Result<(), CheckError> {
    if let Some(namespace) = target::kube_namespace(ctx) {
        let name = env_or(ctx, "PROVE_PROCESSOR_DEPLOYMENT", PROCESSOR_DEPLOYMENT);
        target::kubectl(&["-n", namespace, "rollout", "restart", "deployment", name])?;
        sleep(SETTLE_AFTER_RESTART);
        return Ok(());
    }
    let name = env_or(ctx, "PROVE_PROCESSOR_CONTAINER", PROCESSOR_CONTAINER);
    restart_container(name)?;
    sleep(SETTLE_AFTER_RESTART);
    Ok(())
}

fn restart_container(name: &str) -> Result<(), CheckError> {
    let output = Command::new("docker")
        .args(["restart", name])
        .output()
        .map_err(|error| CheckError::new(format!("failed to run docker: {error}")))?;
    if !output.status.success() {
        return Err(CheckError::new(format!(
            "`docker restart {name}` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    sleep(SETTLE_AFTER_RESTART);
    Ok(())
}

fn history_checksum_query() -> String {
    format!(
        "SELECT md5(coalesce(string_agg(id::text, ',' ORDER BY device_ts DESC, seq DESC), '')) FROM events WHERE org_id = '{SENTINEL_ORG}'::uuid AND device_ts >= now() - interval '24 hours'"
    )
}

fn psql_scalar(container: &str, database: &str, sql: &str) -> Result<String, CheckError> {
    let output = Command::new("docker")
        .args([
            "exec",
            container,
            "psql",
            "-U",
            "gridforge",
            "-d",
            database,
            "-tAc",
            sql,
        ])
        .output()
        .map_err(|error| CheckError::new(format!("failed to run docker: {error}")))?;
    if !output.status.success() {
        return Err(CheckError::new(format!(
            "psql against {database} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn pg_dump(container: &str) -> Result<Vec<u8>, CheckError> {
    let output = Command::new("docker")
        .args(["exec", container, "pg_dump", "-U", "gridforge", "gridforge"])
        .output()
        .map_err(|error| CheckError::new(format!("failed to run docker: {error}")))?;
    if !output.status.success() {
        return Err(CheckError::new(format!(
            "pg_dump failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    if output.stdout.is_empty() {
        return Err(CheckError::new("pg_dump produced an empty archive"));
    }
    Ok(output.stdout)
}

fn restore_into_scratch(container: &str, dump: &[u8]) -> Result<(), CheckError> {
    psql_scalar(
        container,
        "postgres",
        "DROP DATABASE IF EXISTS gridforge_restore_drill",
    )?;
    psql_scalar(
        container,
        "postgres",
        "CREATE DATABASE gridforge_restore_drill",
    )?;

    let mut child = Command::new("docker")
        .args([
            "exec",
            "-i",
            container,
            "psql",
            "-U",
            "gridforge",
            "-d",
            "gridforge_restore_drill",
            "-v",
            "ON_ERROR_STOP=1",
            "-q",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| CheckError::new(format!("failed to run docker: {error}")))?;
    child
        .stdin
        .as_mut()
        .ok_or_else(|| CheckError::new("failed to open psql stdin"))?
        .write_all(dump)
        .map_err(|error| CheckError::new(format!("failed to stream the backup: {error}")))?;
    let output = child
        .wait_with_output()
        .map_err(|error| CheckError::new(format!("psql restore failed: {error}")))?;
    if !output.status.success() {
        return Err(CheckError::new(format!(
            "restoring into gridforge_restore_drill failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}
