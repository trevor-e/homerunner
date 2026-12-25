//! Keeps GitHub's runner program in the runner image current. GitHub refuses
//! runners a few releases old, and just-in-time runners don't update themselves.

use crate::config::RuntimeKind;
use crate::runtime::run;
use crate::scheduler::App;
use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_IMAGE: &str = "homerunner-runner:local";
const PREVIOUS_IMAGE: &str = "homerunner-runner:previous";
pub const LATEST_RUNNER: &str = "ghcr.io/actions/actions-runner:latest";
/// Which `LATEST_RUNNER` image (its id) an image's runner program came from.
pub const RUNNER_SOURCE_LABEL: &str = "homerunner.runner-source";
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// Once a day, and at startup. New runners use the updated image; running jobs
/// keep the one they started with.
pub async fn keep_runner_current(app: Arc<App>) {
    let ours = |rc: &crate::config::RepoConfig| {
        rc.runtime == RuntimeKind::Docker && rc.image == DEFAULT_IMAGE
    };
    if !app.config.repos.iter().any(ours) {
        return;
    }
    let mut installed = String::new();
    loop {
        match refresh(DEFAULT_IMAGE, PREVIOUS_IMAGE, &mut installed).await {
            Ok(true) => app.log(
                "info",
                "image",
                &format!("updated to GitHub's latest runner; the old image is {PREVIOUS_IMAGE}"),
            ),
            Ok(false) => {}
            Err(error) => app.log(
                "warn",
                "image",
                &format!("could not update GitHub's runner, will retry tomorrow: {error:#}"),
            ),
        }
        tokio::time::sleep(CHECK_EVERY).await;
    }
}

/// Puts GitHub's latest runner in `image` if it isn't there yet, tagging the old
/// image `previous`. A failed build leaves `image` as it was. Never puts in the one
/// in `installed` again, so going back to the old image lasts until the next release.
async fn refresh(image: &str, previous: &str, installed: &mut String) -> Result<bool> {
    run(&["docker", "image", "pull", "--quiet", LATEST_RUNNER]).await?;
    let latest = inspect(LATEST_RUNNER, "{{.Id}}").await?;
    let label = format!("{{{{index .Config.Labels \"{RUNNER_SOURCE_LABEL}\"}}}}");
    if *installed == latest || inspect(image, &label).await? == latest {
        return Ok(false);
    }
    run(&["docker", "image", "tag", image, previous]).await?;
    let dir = std::env::temp_dir().join(format!("homerunner-refresh-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("Dockerfile"),
        include_str!("../images/runner/refresh.Dockerfile"),
    )?;
    let built = run(&[
        "docker",
        "build",
        "--build-arg",
        &format!("IMAGE={image}"),
        "--label",
        &format!("{RUNNER_SOURCE_LABEL}={latest}"),
        "-t",
        image,
        &dir.to_string_lossy(),
    ])
    .await;
    let _ = std::fs::remove_dir_all(&dir);
    built?;
    *installed = latest;
    Ok(true)
}

async fn inspect(image: &str, format: &str) -> Result<String> {
    let out = run(&["docker", "image", "inspect", "--format", format, image]).await?;
    Ok(out.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs Docker, the network and a built runner image; works on a copy of it.
    #[tokio::test]
    #[ignore]
    async fn refreshes_once_and_then_leaves_the_image_alone() {
        let image = "homerunner-runner:refresh-test";
        let previous = "homerunner-runner:refresh-test-old";
        let dir = std::env::temp_dir().join("homerunner-refresh-test");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Dockerfile"), format!("FROM {DEFAULT_IMAGE}\n")).unwrap();
        let outdated = format!("{RUNNER_SOURCE_LABEL}=outdated");
        let context = dir.to_string_lossy();
        run(&[
            "docker", "build", "--label", &outdated, "-t", image, &context,
        ])
        .await
        .unwrap();
        let old = inspect(image, "{{.Id}}").await.unwrap();
        let mut installed = String::new();
        assert!(refresh(image, previous, &mut installed).await.unwrap());
        assert_eq!(inspect(previous, "{{.Id}}").await.unwrap(), old);
        // By its label, as after a restart.
        assert!(!refresh(image, previous, &mut String::new()).await.unwrap());
        // Going back holds.
        run(&["docker", "image", "tag", previous, image])
            .await
            .unwrap();
        assert!(!refresh(image, previous, &mut installed).await.unwrap());
        run(&["docker", "image", "rm", image, previous])
            .await
            .unwrap();
    }
}
