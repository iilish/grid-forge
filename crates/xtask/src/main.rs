use std::env;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde_json::{Value, json};

const FORBIDDEN_IN_ADAPTERS: &[&str] = &["sea_orm::", "sqlx::", "gridforge_store::", "rdkafka::"];
const FORBIDDEN_IN_APP: &[&str] = &["axum::", "tower::", "sea_orm::", "sqlx::", "rdkafka::"];
const FORBIDDEN_IN_STORE: &[&str] = &["anyhow::"];
const FORBIDDEN_IN_KAFKA: &[&str] = &["axum::", "anyhow::"];
const FORBIDDEN_IN_CONFIG: &[&str] = &["anyhow::"];
const ARGO_IDLE_TIMEOUT: Duration = Duration::from_secs(900);

mod promote;

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("check-layering") => check_layering(),
        Some("drill-rollback") => {
            let rest: Vec<String> = args.collect();
            if let Err(error) = drill_rollback(&rest) {
                eprintln!("drill-rollback failed: {error:#}");
                std::process::exit(1);
            }
        }
        Some("drill-digests") => {
            if let Err(error) = drill_digests() {
                eprintln!("drill-digests failed: {error:#}");
                std::process::exit(1);
            }
        }
        Some("prod-promote") => {
            let rest: Vec<String> = args.collect();
            if let Err(error) = promote::prod_promote(&rest) {
                eprintln!("prod-promote failed: {error:#}");
                std::process::exit(1);
            }
        }
        Some("prod-sync") => {
            let rest: Vec<String> = args.collect();
            if let Err(error) = promote::prod_sync(&rest) {
                eprintln!("prod-sync failed: {error:#}");
                std::process::exit(1);
            }
        }
        _ => {
            eprintln!("usage: cargo xtask check-layering");
            eprintln!(
                "       cargo xtask drill-rollback <sha256:digest>|--previous [--build-sha <sha>] [--legacy-image]"
            );
            eprintln!("       cargo xtask drill-digests");
            eprintln!("       cargo xtask prod-promote [--dry-run]");
            eprintln!("       cargo xtask prod-sync [--dry-run] [--timeout <seconds>]");
            std::process::exit(64);
        }
    }
}

fn check_layering() {
    let mut violations = 0;

    violations += scan_files(
        &[
            "src/http.rs",
            "src/main.rs",
            "src/self_test.rs",
            "tests/walking_skeleton.rs",
        ],
        FORBIDDEN_IN_ADAPTERS,
        "adapter",
    );
    violations += scan_files(
        &[
            "crates/app/src/error.rs",
            "crates/app/src/health.rs",
            "crates/app/src/ingest.rs",
            "crates/app/src/lib.rs",
            "crates/app/src/metrics.rs",
            "crates/app/src/port.rs",
            "crates/app/src/processor.rs",
            "crates/app/src/state.rs",
            "crates/app/src/views.rs",
            "crates/app/src/worker.rs",
        ],
        FORBIDDEN_IN_APP,
        "app",
    );
    violations += scan_files(
        &[
            "crates/store/src/db.rs",
            "crates/store/src/device.rs",
            "crates/store/src/error.rs",
            "crates/store/src/events.rs",
            "crates/store/src/lib.rs",
            "crates/store/src/migrations.rs",
        ],
        FORBIDDEN_IN_STORE,
        "store",
    );
    violations += scan_files(
        &[
            "crates/kafka/src/consumer.rs",
            "crates/kafka/src/error.rs",
            "crates/kafka/src/lib.rs",
            "crates/kafka/src/producer.rs",
        ],
        FORBIDDEN_IN_KAFKA,
        "kafka",
    );
    violations += scan_files(&["src/config.rs"], FORBIDDEN_IN_CONFIG, "config");

    if violations == 0 {
        println!("layering: no violations");
    } else {
        println!("layering: {violations} violation(s)");
        std::process::exit(1);
    }
}

fn scan_files(paths: &[&str], forbidden: &[&str], layer: &str) -> usize {
    let mut count = 0;
    for path in paths {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) => {
                println!("layering: cannot read {path}: {error}");
                count += 1;
                continue;
            }
        };

        for (index, line) in text.lines().enumerate() {
            for pattern in forbidden {
                if line.contains(pattern) {
                    println!("{path}:{}: {layer} must not use {pattern}", index + 1);
                    count += 1;
                }
            }
        }
    }

    count
}

fn drill_rollback(args: &[String]) -> Result<()> {
    let mut second_digest = None;
    let mut build_sha = None;
    let mut legacy_image = false;
    let mut previous = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--build-sha" => {
                index += 1;
                let value = args.get(index).context("--build-sha requires a value")?;
                build_sha = Some(value.clone());
            }
            "--legacy-image" => {
                legacy_image = true;
            }
            "--previous" => {
                previous = true;
            }
            value if value.starts_with("sha256:") && second_digest.is_none() => {
                second_digest = Some(value.to_string());
            }
            value => bail!("unexpected argument: {value}"),
        }
        index += 1;
    }

    if previous && second_digest.is_some() {
        bail!("pass either a digest or --previous, not both");
    }
    if previous && build_sha.is_some() {
        bail!("--build-sha is not needed with --previous; the history entry carries it");
    }
    let second_digest = match (second_digest, previous) {
        (Some(digest), false) => {
            if !is_digest(&digest) {
                bail!("second digest must be a full sha256 digest");
            }
            Some(digest)
        }
        (None, false) => bail!("missing second image digest (or pass --previous)"),
        _ => None,
    };

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .context("failed to resolve repository root")?;
    let namespace = env::var("STAGING_NAMESPACE").unwrap_or_else(|_| "staging".to_string());
    let deployment =
        env::var("STAGING_DEPLOYMENT").unwrap_or_else(|_| "gridforge-staging".to_string());
    let argo_app = env::var("STAGING_ARGO_APP").unwrap_or_else(|_| "gridforge-staging".to_string());
    let worktree = repo_root.join("target").join("rollback-drill");
    if worktree.exists() {
        bail!(
            "drill worktree already exists at {}; remove it before retrying",
            worktree.display()
        );
    }

    run_in(&repo_root, "git", &["fetch", "origin", "deploy"])?;
    let worktree_arg = worktree.to_string_lossy().to_string();
    run_in_owned(
        &repo_root,
        "git",
        &[
            "worktree".to_string(),
            "add".to_string(),
            "--detach".to_string(),
            worktree_arg,
            "origin/deploy".to_string(),
        ],
    )?;

    let target = StagingTarget {
        namespace,
        deployment,
        argo_app,
    };
    let result = drill_in_worktree(
        &repo_root,
        &worktree,
        &target,
        second_digest.as_deref(),
        build_sha.as_deref(),
        legacy_image,
    );
    match result {
        Ok(()) => {
            let _ = run_in_owned(
                &repo_root,
                "git",
                &[
                    "worktree".to_string(),
                    "remove".to_string(),
                    "--force".to_string(),
                    worktree.to_string_lossy().to_string(),
                ],
            );
            Ok(())
        }
        Err(error) => {
            eprintln!(
                "drill worktree left at {}; restore the original staging values before retrying",
                worktree.display()
            );
            Err(error)
        }
    }
}

struct StagingTarget {
    namespace: String,
    deployment: String,
    argo_app: String,
}

fn drill_in_worktree(
    repo_root: &Path,
    worktree: &Path,
    target: &StagingTarget,
    second_digest: Option<&str>,
    build_sha: Option<&str>,
    legacy_image: bool,
) -> Result<()> {
    let namespace = target.namespace.as_str();
    let deployment = target.deployment.as_str();
    let argo_app = target.argo_app.as_str();
    let values_path = worktree.join("deploy/envs/staging/values.yaml");
    let original = fs::read(&values_path)
        .with_context(|| format!("failed to read {}", values_path.display()))?;

    let first_digest = kubectl_value(
        repo_root,
        &[
            "get",
            "deployment",
            deployment,
            "-n",
            namespace,
            "-o",
            "jsonpath={.metadata.annotations.gridforge\\.io/image-digest}",
        ],
    )?;
    let first_sha = kubectl_value(
        repo_root,
        &[
            "get",
            "deployment",
            deployment,
            "-n",
            namespace,
            "-o",
            "jsonpath={.metadata.annotations.gridforge\\.io/build-sha}",
        ],
    )?;
    if first_digest.is_empty() || first_sha.is_empty() {
        bail!("staging deployment is missing the build SHA or image digest annotation");
    }

    let (second_digest, second_sha) = match second_digest {
        Some(digest) => {
            if first_digest == digest {
                bail!("second digest equals the current staging digest");
            }
            let second_sha = match build_sha {
                Some(sha) => sha.to_string(),
                None => {
                    let values_arg = values_path.to_string_lossy().to_string();
                    let repository = run_in(
                        worktree,
                        "yq",
                        &["-r", ".image.repository", values_arg.as_str()],
                    )?;
                    let repository = String::from_utf8(repository.stdout)
                        .context("yq repository output is not UTF-8")?
                        .trim()
                        .to_string();
                    if repository.is_empty() {
                        bail!("staging values have no image.repository");
                    }
                    let image = format!("{repository}@{digest}");
                    let config = run_in(repo_root, "crane", &["config", &image])
                        .context("failed to read the second image metadata; pass --build-sha")?;
                    let config: Value = serde_json::from_slice(&config.stdout)
                        .context("crane config output is not JSON")?;
                    config
                        .pointer("/config/Labels/org.opencontainers.image.revision")
                        .and_then(Value::as_str)
                        .filter(|sha| !sha.is_empty())
                        .context(
                            "second image has no org.opencontainers.image.revision label; pass --build-sha",
                        )?
                        .to_string()
                }
            };
            (digest.to_string(), second_sha)
        }
        None => {
            let history = staging_history(repo_root)?;
            let Some((digest, build_sha)) = pick_previous(&history, &first_digest) else {
                bail!(
                    "no previous staging digest found in deploy history; pass an explicit digest"
                );
            };
            println!("picked previous release {digest} (build {build_sha}) from deploy history");
            (digest.to_string(), build_sha.to_string())
        }
    };

    set_staging_values(
        worktree,
        &values_path,
        &second_digest,
        &second_sha,
        legacy_image,
    )?;
    let d2_revision = commit_and_push(
        worktree,
        &["deploy/envs/staging/values.yaml"],
        &format!("chore: rollback drill deploy {second_sha}"),
    )?;
    wait_for_digest(repo_root, namespace, deployment, &second_digest)?;
    wait_for_argo_idle(repo_root, argo_app, &d2_revision)?;

    let started_at = Utc::now();
    fs::write(&values_path, &original)
        .with_context(|| format!("failed to restore {}", values_path.display()))?;
    let restore_revision = commit_and_push(
        worktree,
        &["deploy/envs/staging/values.yaml"],
        &format!("chore: rollback drill restore {first_sha}"),
    )?;
    wait_for_digest(repo_root, namespace, deployment, &first_digest)?;
    wait_for_argo_idle(repo_root, argo_app, &restore_revision)?;
    let finished_at = Utc::now();
    let seconds = finished_at
        .signed_duration_since(started_at)
        .num_seconds()
        .max(0);

    let evidence = json!({
        "from_digest": second_digest,
        "to_digest": first_digest,
        "started_at": started_at.to_rfc3339(),
        "finished_at": finished_at.to_rfc3339(),
        "seconds": seconds,
    });
    let evidence_path = worktree.join("prove/evidence/rollback.json");
    if let Some(parent) = evidence_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::write(
        &evidence_path,
        serde_json::to_vec_pretty(&evidence).context("failed to encode evidence")?,
    )
    .with_context(|| format!("failed to write {}", evidence_path.display()))?;
    commit_and_push(
        worktree,
        &["prove/evidence/rollback.json"],
        "chore: record rollback evidence",
    )?;

    println!(
        "rollback drill passed: {second_digest} -> {first_digest} in {seconds}s; evidence committed to deploy"
    );
    Ok(())
}

fn set_staging_values(
    worktree: &Path,
    values_path: &Path,
    digest: &str,
    build_sha: &str,
    legacy_image: bool,
) -> Result<()> {
    let mut expression = format!(
        ".image.tag = \"{build_sha}\" | .image.digest = \"{digest}\" | .buildSha = \"{build_sha}\" | .migration.enabled = false"
    );
    if legacy_image {
        expression.push_str(" | .processor.enabled = false");
    }
    let path = values_path.to_string_lossy().to_string();
    run_in(worktree, "yq", &["-i", expression.as_str(), path.as_str()])?;
    Ok(())
}

fn commit_and_push(worktree: &Path, paths: &[&str], message: &str) -> Result<String> {
    let mut add = vec!["add".to_string()];
    add.extend(paths.iter().map(|path| path.to_string()));
    run_in_owned(worktree, "git", &add)?;
    run_in(
        worktree,
        "git",
        &[
            "-c",
            "user.name=gridforge-drill",
            "-c",
            "user.email=gridforge-drill@localhost",
            "commit",
            "-m",
            message,
        ],
    )?;
    run_in(worktree, "git", &["push", "origin", "HEAD:deploy"])?;
    let revision = run_in(worktree, "git", &["rev-parse", "HEAD"])?;
    Ok(String::from_utf8_lossy(&revision.stdout).trim().to_string())
}

fn wait_for_digest(
    repo_root: &Path,
    namespace: &str,
    deployment: &str,
    digest: &str,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        let current = kubectl_value(
            repo_root,
            &[
                "get",
                "deployment",
                deployment,
                "-n",
                namespace,
                "-o",
                "jsonpath={.metadata.annotations.gridforge\\.io/image-digest}",
            ],
        )?;
        if current == digest {
            let resource = format!("deployment/{deployment}");
            let _ = run_in_owned(
                repo_root,
                "kubectl",
                &[
                    "rollout".to_string(),
                    "status".to_string(),
                    resource,
                    "-n".to_string(),
                    namespace.to_string(),
                    "--timeout=60s".to_string(),
                ],
            );
            let current = kubectl_value(
                repo_root,
                &[
                    "get",
                    "deployment",
                    deployment,
                    "-n",
                    namespace,
                    "-o",
                    "jsonpath={.metadata.annotations.gridforge\\.io/image-digest}",
                ],
            )?;
            if current == digest {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for staging digest {digest}; current digest is {current}");
        }
        sleep(Duration::from_secs(3));
    }
}

fn wait_for_argo_idle(repo_root: &Path, app: &str, revision: &str) -> Result<()> {
    let deadline = Instant::now() + ARGO_IDLE_TIMEOUT;
    loop {
        let status = kubectl_value(
            repo_root,
            &[
                "get",
                "application",
                app,
                "-n",
                "argocd",
                "-o",
                "jsonpath={.status.sync.revision} {.status.health.status} {.status.operationState.finishedAt}",
            ],
        )?;
        let mut fields = status.split_whitespace();
        let synced = fields.next().unwrap_or_default();
        let health = fields.next().unwrap_or_default();
        let finished_at = fields.next().unwrap_or_default();
        if synced == revision && health == "Healthy" && !finished_at.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out waiting for Argo application {app} to settle at {revision}; synced={synced} health={health} operation finished_at={finished_at}"
            );
        }
        sleep(Duration::from_secs(5));
    }
}

fn kubectl_value(repo_root: &Path, args: &[&str]) -> Result<String> {
    let output = run_in(repo_root, "kubectl", args)?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn run_in(dir: &Path, program: &str, args: &[&str]) -> Result<Output> {
    let output = Command::new(program)
        .current_dir(dir)
        .args(args)
        .output()
        .with_context(|| format!("failed to run `{program} {}`", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "`{program} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output)
}

fn run_in_owned(dir: &Path, program: &str, args: &[String]) -> Result<Output> {
    let output = Command::new(program)
        .current_dir(dir)
        .args(args)
        .output()
        .with_context(|| format!("failed to run `{program} {}`", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "`{program} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output)
}

fn is_digest(value: &str) -> bool {
    value.len() == 71
        && value.starts_with("sha256:")
        && value[7..]
            .chars()
            .all(|character| character.is_ascii_hexdigit())
}

const STAGING_VALUES_PATH: &str = "deploy/envs/staging/values.yaml";
const DIGEST_HISTORY_LIMIT: usize = 5;

fn drill_digests() -> Result<()> {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .context("failed to resolve repository root")?;
    let history = staging_history(&repo_root)?;
    if history.is_empty() {
        bail!("no staging digests found in deploy history");
    }
    println!("staging image digests on origin/deploy (newest first):");
    for (index, (digest, build_sha, date)) in history.iter().take(DIGEST_HISTORY_LIMIT).enumerate()
    {
        println!("  {}. {digest}  build {build_sha}  {date}", index + 1);
    }
    println!("pick any digest other than the current staging digest:");
    println!("  just drill-rollback <digest>       # add --legacy-image for pre-processor images");
    println!("  just drill-rollback --previous    # auto-picks the newest distinct digest");
    Ok(())
}

fn staging_history(repo_root: &Path) -> Result<Vec<(String, String, String)>> {
    run_in(repo_root, "git", &["fetch", "origin", "deploy"])?;
    let log = run_in(
        repo_root,
        "git",
        &[
            "log",
            "origin/deploy",
            "-30",
            "--format=%H %cI",
            "--",
            STAGING_VALUES_PATH,
        ],
    )?;
    let text = String::from_utf8_lossy(&log.stdout).into_owned();
    let mut history: Vec<(String, String, String)> = Vec::new();
    for line in text.lines() {
        let mut parts = line.splitn(2, ' ');
        let Some(commit) = parts.next() else {
            continue;
        };
        let date = parts.next().unwrap_or_default().to_string();
        let blob = run_in(
            repo_root,
            "git",
            &["show", &format!("{commit}:{STAGING_VALUES_PATH}")],
        )?;
        let values = String::from_utf8_lossy(&blob.stdout).into_owned();
        let Some((digest, build_sha)) = staging_release(&values) else {
            continue;
        };
        if history.iter().any(|(seen, _, _)| seen == &digest) {
            continue;
        }
        history.push((digest, build_sha, date));
    }
    Ok(history)
}

fn staging_release(values: &str) -> Option<(String, String)> {
    let mut digest = None;
    let mut build_sha = None;
    let mut in_image_block = false;
    for line in values.lines() {
        if !line.starts_with(' ') {
            in_image_block = line == "image:";
            if let Some(rest) = line.strip_prefix("buildSha:")
                && build_sha.is_none()
            {
                build_sha = Some(rest.trim().trim_matches('"').to_string());
            }
            continue;
        }
        if in_image_block
            && let Some(rest) = line.trim_start().strip_prefix("digest:")
            && digest.is_none()
        {
            digest = Some(rest.trim().trim_matches('"').to_string());
        }
    }
    Some((digest?, build_sha?))
}

fn pick_previous<'a>(
    history: &'a [(String, String, String)],
    current: &str,
) -> Option<(&'a str, &'a str)> {
    history
        .iter()
        .find(|(digest, _, _)| digest != current)
        .map(|(digest, build_sha, _)| (digest.as_str(), build_sha.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALUES: &str = "image:\n  repository: ghcr.io/iilish/grid-forge\n  tag: 1293407e2c38e76ba45067450b2ba9e452c52cfd\n  digest: sha256:6e5b305ea1f9e39156c39a4f69d08e7eb06f8d6bd92b58bfa8884109a6b625eb\nbuildSha: 1293407e2c38e76ba45067450b2ba9e452c52cfd\norgId: \"00000000-0000-0000-0000-000000000001\"\nlogFilter: \"info,gridforge=debug\"\nproof:\n  enabled: true\n  image:\n    repository: ghcr.io/iilish/grid-forge-proof\n    tag: 1293407e2c38e76ba45067450b2ba9e452c52cfd\n    digest: sha256:270dc7bd0e19c2ee26bfa54f4f01cb8ae0d6fa4f6a7e5a7095b45f421e66beef\n";

    #[test]
    fn staging_release_reads_top_level_image_and_build_sha() {
        let (digest, build_sha) = staging_release(VALUES).expect("parse failed");
        assert_eq!(
            digest,
            "sha256:6e5b305ea1f9e39156c39a4f69d08e7eb06f8d6bd92b58bfa8884109a6b625eb"
        );
        assert_eq!(build_sha, "1293407e2c38e76ba45067450b2ba9e452c52cfd");
    }

    #[test]
    fn staging_release_rejects_incomplete_values() {
        assert_eq!(staging_release("image:\n  digest: sha256:abc\n"), None);
        assert_eq!(staging_release("buildSha: abc\n"), None);
    }

    #[test]
    fn pick_previous_skips_current_digest() {
        let history = vec![
            (
                "sha256:current".to_string(),
                "sha-current".to_string(),
                "2026-12-07".to_string(),
            ),
            (
                "sha256:older".to_string(),
                "sha-older".to_string(),
                "2026-12-05".to_string(),
            ),
        ];
        assert_eq!(
            pick_previous(&history, "sha256:current"),
            Some(("sha256:older", "sha-older"))
        );
        let single = vec![(
            "sha256:current".to_string(),
            "sha-current".to_string(),
            "2026-12-07".to_string(),
        )];
        assert_eq!(pick_previous(&single, "sha256:current"), None);
    }
}
