use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use super::is_digest;
use super::run_in;

const STAGING_SPEC: &str = "origin/deploy:deploy/envs/staging/values.yaml";
const PROD_SPEC: &str = "origin/main:deploy/envs/prod/values.yaml";
const PROMOTE_STATUS: &str = "prove/staging";
const SYNC_STATUS: &str = "prove/prod";

#[derive(Debug, Clone)]
struct Release {
    app_repository: String,
    app_digest: String,
    build_sha: String,
    proof_repository: String,
    proof_digest: String,
}

impl Release {
    fn validate(&self) -> Result<()> {
        if self.app_repository.is_empty() || self.proof_repository.is_empty() {
            bail!("image repositories are empty");
        }
        if self.build_sha.len() != 40 || !self.build_sha.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!(
                "build SHA is not a full 40-character git SHA: {}",
                self.build_sha
            );
        }
        if !is_digest(&self.app_digest) {
            bail!(
                "app image digest is not a full sha256 digest: {}",
                self.app_digest
            );
        }
        if !is_digest(&self.proof_digest) {
            bail!(
                "proof image digest is not a full sha256 digest: {}",
                self.proof_digest
            );
        }
        Ok(())
    }

    fn is_same_image(&self, other: &Release) -> bool {
        self.build_sha == other.build_sha
            && self.app_digest == other.app_digest
            && self.proof_digest == other.proof_digest
    }
}

#[derive(Debug, PartialEq)]
struct PromotionPlan {
    branch: String,
    title: String,
}

fn promotion_plan(staging: &Release, prod: &Release) -> Result<Option<PromotionPlan>> {
    if staging.is_same_image(prod) {
        return Ok(None);
    }
    if !prod.app_repository.is_empty() && prod.app_repository != staging.app_repository {
        bail!(
            "prod image repository {} does not match staging {}",
            prod.app_repository,
            staging.app_repository
        );
    }
    Ok(Some(PromotionPlan {
        branch: format!("release/prod-{}", &staging.build_sha[..7]),
        title: format!("chore: promote {} to prod [skip ci]", staging.build_sha),
    }))
}

#[derive(Debug, PartialEq)]
enum SyncAction {
    Wait,
    Succeeded,
    Failed(String),
}

fn sync_action(status: Option<&(String, String)>) -> SyncAction {
    match status {
        None => SyncAction::Wait,
        Some((state, description)) if state == "success" => SyncAction::Succeeded,
        Some((state, description)) if state == "failure" || state == "error" => {
            SyncAction::Failed(format!("{SYNC_STATUS}: {state}: {description}"))
        }
        Some(_) => SyncAction::Wait,
    }
}

pub fn prod_promote(args: &[String]) -> Result<()> {
    validate_args(args, &["--dry-run"])?;
    let dry_run = parse_flag(args, "--dry-run")?;
    let root = repo_root()?;

    run_in(&root, "git", &["fetch", "origin", "main", "deploy"])?;
    let staging = load_release(&root, STAGING_SPEC)?;
    staging.validate()?;
    require_status(&staging.build_sha, PROMOTE_STATUS)?;

    let prod = load_release(&root, PROD_SPEC)?;
    let plan = match promotion_plan(&staging, &prod)? {
        Some(plan) => plan,
        None => {
            println!(
                "prod already runs {}: nothing to promote",
                staging.build_sha
            );
            return Ok(());
        }
    };

    println!("staging build: {}", staging.build_sha);
    println!(
        "app image: {}@{}",
        staging.app_repository, staging.app_digest
    );
    println!(
        "proof image: {}@{}",
        staging.proof_repository, staging.proof_digest
    );
    println!("branch: {}", plan.branch);
    println!("PR title: {}", plan.title);
    let branch = plan.branch;
    let title = plan.title;

    if dry_run {
        println!("dry run: no branch, commit, push or PR created");
        return Ok(());
    }

    let worktree = root.join("target").join("prod-promote");
    if worktree.exists() {
        bail!(
            "prod-promote worktree already exists at {}; remove it before retrying",
            worktree.display()
        );
    }

    match promote_in_worktree(&root, &worktree, &branch, &staging, &title) {
        Ok(url) => {
            let _ = run_in(
                &root,
                "git",
                &["worktree", "remove", "--force", &worktree.to_string_lossy()],
            );
            println!("PR: {url}");
            println!("after approval and merge: just prod-sync");
            Ok(())
        }
        Err(error) => {
            eprintln!(
                "prod-promote worktree left at {}; remove it or inspect it before retrying",
                worktree.display()
            );
            Err(error)
        }
    }
}

fn promote_in_worktree(
    root: &Path,
    worktree: &Path,
    branch: &str,
    staging: &Release,
    title: &str,
) -> Result<String> {
    run_in(
        root,
        "git",
        &[
            "worktree",
            "add",
            "--detach",
            &worktree.to_string_lossy(),
            "origin/main",
        ],
    )?;
    run_in(worktree, "git", &["switch", "-c", branch])?;

    let values = worktree.join("deploy/envs/prod/values.yaml");
    let path = values.to_string_lossy().to_string();
    let expression = format!(
        ".image.tag = \"{}\" | .image.digest = \"{}\" | .buildSha = \"{}\" | .proof.image.tag = \"{}\" | .proof.image.digest = \"{}\"",
        staging.build_sha,
        staging.app_digest,
        staging.build_sha,
        staging.build_sha,
        staging.proof_digest
    );
    run_in(worktree, "yq", &["-i", &expression, &path])?;

    run_in(worktree, "git", &["add", "deploy/envs/prod/values.yaml"])?;
    run_in(
        worktree,
        "git",
        &[
            "-c",
            "user.name=gridforge-promote",
            "-c",
            "user.email=gridforge-promote@localhost",
            "commit",
            "-m",
            &format!("chore: promote {} to prod", staging.build_sha),
        ],
    )?;
    run_in(worktree, "git", &["push", "-u", "origin", branch])?;

    if let Some(url) = existing_pull_request(branch)? {
        return Ok(url);
    }

    let body = format!(
        "Promotes the staging image built for `{}` to prod.\n\n\
- app image: `{}@{}`\n\
- proof image: `{}@{}`\n\
- staging proof: `{PROMOTE_STATUS}` is green for this build\n\n\
This PR changes only prod values. It is merged with `[skip ci]` so the release\n\
workflow does not rebuild; prod deploys the same digests.\n\n\
After merge: `just prod-sync`.\n",
        staging.build_sha,
        staging.app_repository,
        staging.app_digest,
        staging.proof_repository,
        staging.proof_digest
    );
    let output = gh(&[
        "pr", "create", "--base", "main", "--head", branch, "--title", title, "--body", &body,
    ])?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn prod_sync(args: &[String]) -> Result<()> {
    validate_args(args, &["--dry-run", "--timeout"])?;
    let dry_run = parse_flag(args, "--dry-run")?;
    let timeout = parse_value(args, "--timeout")?
        .map(|value| value.parse::<u64>())
        .transpose()
        .context("--timeout must be a number of seconds")?
        .unwrap_or(600);

    let root = repo_root()?;
    run_in(&root, "git", &["fetch", "origin", "main"])?;
    let prod = load_release(&root, PROD_SPEC)?;
    prod.validate()?;

    println!("prod build: {}", prod.build_sha);
    println!("app image: {}@{}", prod.app_repository, prod.app_digest);
    println!(
        "proof image: {}@{}",
        prod.proof_repository, prod.proof_digest
    );

    if dry_run {
        println!("dry run: no Argo sync or status polling");
        match latest_status(&prod.build_sha, SYNC_STATUS)? {
            Some((state, description)) => println!("current {SYNC_STATUS}: {state}: {description}"),
            None => println!("current {SYNC_STATUS}: none"),
        }
        return Ok(());
    }

    run_in(&root, "just", &["argocd-port-forward-bg", "8090"])?;
    run_in(
        &root,
        "argocd",
        &["app", "sync", "gridforge-prod", "--grpc-web"],
    )
    .context("argocd sync failed; run `just argocd-login` first")?;
    run_in(
        &root,
        "argocd",
        &[
            "app",
            "wait",
            "gridforge-prod",
            "--grpc-web",
            "--health",
            "--sync",
            "--timeout",
            &timeout.to_string(),
                    ],
    )
    .context("argocd wait failed; run `just argocd-login` first")?;

    let deadline = Instant::now() + Duration::from_secs(timeout);
    loop {
        match latest_status(&prod.build_sha, SYNC_STATUS)? {
            Some(status) => match sync_action(Some(&status)) {
                SyncAction::Succeeded => {
                    println!("{SYNC_STATUS}: success: {}", status.1);
                    return Ok(());
                }
                SyncAction::Failed(message) => bail!(message),
                SyncAction::Wait => {
                    println!("{SYNC_STATUS}: {}: {}", status.0, status.1)
                }
            },
            None => println!("{SYNC_STATUS}: no status yet"),
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for {SYNC_STATUS} on {}", prod.build_sha);
        }
        sleep(Duration::from_secs(10));
    }
}

fn load_release(root: &Path, spec: &str) -> Result<Release> {
    let output = run_in(root, "git", &["show", spec])?;
    let dir = root.join("target").join("prod-values");
    fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
    let file_name = if spec.starts_with("origin/deploy") {
        "staging.yaml"
    } else {
        "prod.yaml"
    };
    let file = dir.join(file_name);
    fs::write(&file, &output.stdout)
        .with_context(|| format!("failed to write {}", file.display()))?;

    Ok(Release {
        app_repository: yaml_string(&file, ".image.repository")?,
        app_digest: yaml_string(&file, ".image.digest")?,
        build_sha: yaml_string(&file, ".buildSha")?,
        proof_repository: yaml_string(&file, ".proof.image.repository")?,
        proof_digest: yaml_string(&file, ".proof.image.digest")?,
    })
}

fn yaml_string(file: &Path, expression: &str) -> Result<String> {
    let path = file.to_string_lossy().to_string();
    let output = run_in(
        file.parent().unwrap_or(Path::new(".")),
        "yq",
        &["-r", expression, &path],
    )?;
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if value == "null" {
        return Ok(String::new());
    }
    Ok(value)
}

fn require_status(build_sha: &str, context: &str) -> Result<()> {
    match latest_status(build_sha, context)? {
        Some((state, _)) if state == "success" => Ok(()),
        Some((state, description)) => {
            bail!("{context} is {state} for {build_sha}: {description}")
        }
        None => bail!("{context} has no status for {build_sha}"),
    }
}

fn latest_status(build_sha: &str, context: &str) -> Result<Option<(String, String)>> {
    let repo = github_repo()?;
    let output = gh(&["api", &format!("repos/{repo}/commits/{build_sha}/statuses")])?;
    let statuses: Vec<Value> = serde_json::from_slice(&output.stdout)
        .context("GitHub commit statuses response is not JSON")?;
    for status in statuses {
        if status.get("context").and_then(Value::as_str) == Some(context) {
            let state = status
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let description = status
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            return Ok(Some((state, description)));
        }
    }
    Ok(None)
}

fn existing_pull_request(branch: &str) -> Result<Option<String>> {
    let output = gh(&[
        "pr", "list", "--head", branch, "--state", "open", "--json", "url",
    ])?;
    let value: Value =
        serde_json::from_slice(&output.stdout).context("gh pr list response is not JSON")?;
    Ok(value
        .as_array()
        .and_then(|items| items.first())
        .and_then(|item| item.get("url"))
        .and_then(Value::as_str)
        .map(str::to_string))
}

fn github_repo() -> Result<String> {
    let output = gh(&[
        "repo",
        "view",
        "--json",
        "nameWithOwner",
        "-q",
        ".nameWithOwner",
    ])?;
    let repo = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if repo.is_empty() {
        bail!("could not determine the GitHub repository with `gh repo view`");
    }
    Ok(repo)
}

fn gh(args: &[&str]) -> Result<Output> {
    let output = Command::new("gh")
        .args(args)
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .output()
        .with_context(|| format!("failed to run `gh {}`", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "`gh {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output)
}

fn parse_flag(args: &[String], flag: &str) -> Result<bool> {
    let count = args.iter().filter(|arg| *arg == flag).count();
    if count > 1 {
        bail!("{flag} may only be passed once");
    }
    Ok(count == 1)
}

fn validate_args(args: &[String], allowed: &[&str]) -> Result<()> {
    let mut expecting_value = false;
    for arg in args {
        if expecting_value {
            expecting_value = false;
            continue;
        }
        if allowed.contains(&arg.as_str()) {
            if arg == "--timeout" {
                expecting_value = true;
            }
            continue;
        }
        bail!("unexpected argument: {arg}");
    }
    if expecting_value {
        bail!("--timeout requires a value");
    }
    Ok(())
}

fn parse_value(args: &[String], flag: &str) -> Result<Option<String>> {
    if !args.iter().any(|arg| arg == flag) {
        return Ok(None);
    }
    let count = args.iter().filter(|arg| arg == &flag).count();
    if count != 1 {
        bail!("{flag} may only be passed once");
    }
    let index = args
        .iter()
        .position(|arg| arg == flag)
        .context("flag is absent")?;
    let value = args
        .get(index + 1)
        .context(format!("{flag} requires a value"))?;
    if value.starts_with("--") {
        bail!("{flag} requires a value");
    }
    Ok(Some(value.clone()))
}

fn repo_root() -> Result<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .context("failed to resolve repository root")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release() -> Release {
        Release {
            app_repository: "ghcr.io/iilish/grid-forge".into(),
            app_digest: format!("sha256:{}", "a".repeat(64)),
            build_sha: "a".repeat(40),
            proof_repository: "ghcr.io/iilish/grid-forge-proof".into(),
            proof_digest: format!("sha256:{}", "b".repeat(64)),
        }
    }

    #[test]
    fn release_validation_accepts_complete_release() {
        release().validate().unwrap();
    }

    #[test]
    fn release_validation_rejects_partial_values() {
        let mut value = release();
        value.app_digest = String::new();
        assert!(value.validate().is_err());
    }

    #[test]
    fn unknown_args_are_rejected() {
        let error =
            validate_args(&["--bogus".to_string()], &["--dry-run", "--timeout"]).unwrap_err();
        assert!(error.to_string().contains("unexpected argument: --bogus"));
    }

    #[test]
    fn timeout_value_is_accepted() {
        validate_args(
            &["--timeout".to_string(), "120".to_string()],
            &["--dry-run", "--timeout"],
        )
        .unwrap();
        assert_eq!(
            parse_value(&["--timeout".to_string(), "120".to_string()], "--timeout")
                .unwrap()
                .as_deref(),
            Some("120")
        );
    }

    #[test]
    fn absent_timeout_is_none() {
        assert_eq!(parse_value(&[], "--timeout").unwrap(), None);
    }

    #[test]
    fn same_release_is_detected() {
        assert!(release().is_same_image(&release()));
    }

    #[test]
    fn promotion_plan_returns_none_when_prod_is_current() {
        let staging = release();
        assert_eq!(promotion_plan(&staging, &staging.clone()).unwrap(), None);
    }

    #[test]
    fn promotion_plan_builds_branch_and_title() {
        let staging = release();
        let mut prod = staging.clone();
        prod.app_digest = format!("sha256:{}", "c".repeat(64));
        let plan = promotion_plan(&staging, &prod).unwrap().unwrap();
        assert_eq!(plan.branch, "release/prod-aaaaaaa");
        assert_eq!(
            plan.title,
            format!("chore: promote {} to prod [skip ci]", "a".repeat(40))
        );
    }

    #[test]
    fn promotion_plan_rejects_repository_mismatch() {
        let staging = release();
        let mut prod = staging.clone();
        prod.app_digest = format!("sha256:{}", "c".repeat(64));
        prod.app_repository = "ghcr.io/other/grid-forge".into();
        let error = promotion_plan(&staging, &prod).unwrap_err();
        assert!(error.to_string().contains("does not match staging"));
    }

    #[test]
    fn promotion_plan_allows_unpopulated_prod_values() {
        let staging = release();
        let prod = Release {
            app_repository: String::new(),
            app_digest: String::new(),
            build_sha: String::new(),
            proof_repository: String::new(),
            proof_digest: String::new(),
        };
        assert!(promotion_plan(&staging, &prod).is_ok());
    }

    #[test]
    fn sync_action_waits_without_status() {
        assert_eq!(sync_action(None), SyncAction::Wait);
    }

    #[test]
    fn sync_action_waits_on_pending_status() {
        let status = ("pending".to_string(), "running".to_string());
        assert_eq!(sync_action(Some(&status)), SyncAction::Wait);
    }

    #[test]
    fn sync_action_succeeds_on_success_status() {
        let status = ("success".to_string(), "4 pass".to_string());
        assert_eq!(sync_action(Some(&status)), SyncAction::Succeeded);
    }

    #[test]
    fn sync_action_fails_on_failure_status() {
        let status = ("failure".to_string(), "1 fail".to_string());
        assert_eq!(
            sync_action(Some(&status)),
            SyncAction::Failed("prove/prod: failure: 1 fail".to_string())
        );
    }

    #[test]
    fn sync_action_fails_on_error_status() {
        let status = ("error".to_string(), "boom".to_string());
        assert_eq!(
            sync_action(Some(&status)),
            SyncAction::Failed("prove/prod: error: boom".to_string())
        );
    }
}
