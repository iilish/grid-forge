use std::process::Command;
use std::sync::LazyLock;

use regex::Regex;

use crate::model::{CheckError, Ctx};

static DATA_BUILD_SHA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"data-build-sha="([^"]*)""#).expect("data-build-sha pattern is valid")
});

pub(crate) fn kubectl(args: &[&str]) -> Result<String, CheckError> {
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

pub(crate) fn kube_namespace(ctx: &Ctx) -> Option<&str> {
    ctx.get("KUBE_NAMESPACE")
        .filter(|value| !value.trim().is_empty())
}

pub(crate) fn deployment_name(ctx: &Ctx) -> &str {
    ctx.get("PROVE_DEPLOYMENT")
        .filter(|value| !value.is_empty())
        .unwrap_or("gridforge")
}

pub(crate) fn deployment_annotation(
    ctx: &Ctx,
    deployment: &str,
    key: &str,
) -> Result<String, CheckError> {
    let namespace = kube_namespace(ctx)
        .ok_or_else(|| CheckError::new("KUBE_NAMESPACE is required for cluster checks"))?;
    deployment_annotation_in(namespace, deployment, key)
}

pub(crate) fn deployment_annotation_in(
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

pub(crate) fn page_build_sha(ctx: &Ctx) -> Result<String, CheckError> {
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

pub fn target_mismatch(page: Option<&str>, cluster: Option<&str>) -> Option<String> {
    let (page, cluster) = (page?, cluster?);
    if page == cluster {
        return None;
    }
    Some(format!(
        "BASE_URL serves build {page} but the cluster deployment runs build {cluster}"
    ))
}

pub fn preflight(ctx: &Ctx) -> Result<(), String> {
    if ctx.env_name == "local" {
        return Ok(());
    }
    if kube_namespace(ctx).is_none() {
        return Ok(());
    }
    if ctx.base_url().is_empty() {
        return Ok(());
    }
    if std::env::var("PROVE_SKIP_TARGET_CHECK").is_ok_and(|value| !value.is_empty()) {
        println!("target check skipped: PROVE_SKIP_TARGET_CHECK is set");
        return Ok(());
    }

    let page = page_build_sha(ctx).map_err(|error| {
        format!(
            "cannot fingerprint {}: {error}; start the port-forward first",
            ctx.base_url()
        )
    })?;
    let namespace = kube_namespace(ctx).unwrap_or_default();
    let deployment = deployment_name(ctx);
    let cluster = deployment_annotation(ctx, deployment, "gridforge.io/build-sha")
        .map_err(|error| format!("cannot read the cluster build SHA for {deployment}: {error}"))?;

    match target_mismatch(Some(&page), Some(&cluster)) {
        None => Ok(()),
        Some(reason) => Err(format!(
            "{reason}\nstart the forward to the right target first:\n  RELEASE={deployment} NAMESPACE={namespace} just port-forward 18080\n  export BASE_URL=http://localhost:18080"
        )),
    }
}

pub fn banner(ctx: &Ctx) {
    let base_url = if ctx.base_url().is_empty() {
        "(unset)"
    } else {
        ctx.base_url()
    };
    if ctx.env_name == "local" || kube_namespace(ctx).is_none() {
        println!("target: env={} BASE_URL={}", ctx.env_name, base_url);
        return;
    }
    let namespace = kube_namespace(ctx).unwrap_or_default();
    let deployment = deployment_name(ctx);
    let page = page_build_sha(ctx).unwrap_or_else(|error| format!("unavailable ({error})"));
    let cluster = deployment_annotation(ctx, deployment, "gridforge.io/build-sha")
        .unwrap_or_else(|error| format!("unavailable ({error})"));
    println!(
        "target: env={} BASE_URL={} namespace={namespace} deployment={deployment} page_build={page} cluster_build={cluster}",
        ctx.env_name, base_url
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_builds_are_accepted() {
        assert_eq!(target_mismatch(Some("abc123"), Some("abc123")), None);
    }

    #[test]
    fn differing_builds_report_both_values() {
        let reason = target_mismatch(Some("dev"), Some("7fb3ba1")).unwrap();
        assert!(reason.contains("dev"));
        assert!(reason.contains("7fb3ba1"));
    }

    #[test]
    fn missing_fingerprints_skip_the_check() {
        assert_eq!(target_mismatch(None, Some("abc123")), None);
        assert_eq!(target_mismatch(Some("abc123"), None), None);
    }
}
