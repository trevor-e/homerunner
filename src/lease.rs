//! CPU leases: a project asks for a bigger share of the CPU for a while.
//!
//! Projects that are busy split the CPU evenly; one with a lease counts as
//! several. Shares are kernel weights, so they only matter while the CPU is
//! contended: nothing is set aside, and leases can't promise more CPU than the
//! machine has. A lease covers the project's CI runners here and, with
//! `lease_slice` configured, a systemd user slice where its local builds run.

use crate::scheduler::App;
use crate::store::now;
use anyhow::{ensure, Context, Result};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

pub const MAX_SHARE: u32 = 10;
pub const MAX_LEASE_S: f64 = 12.0 * 3600.0;
const APPLY_EVERY: Duration = Duration::from_secs(5);

/// Weight of one share, split over the project's busy runners. Five runners get
/// 100 each, the kernel's default, so CI holds its own beside other containers.
const RUNNER_WEIGHT_PER_SHARE: u32 = 500;
/// Weight of one share for a project's slice (systemd's default).
const SLICE_WEIGHT_PER_SHARE: u32 = 100;

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Lease {
    pub project: String,
    pub share: u32,
    pub expires_at: f64,
    pub note: Option<String>,
}

/// "owner/name" or "name" -> "name": local checkouts know only the name.
pub fn project_name(value: &str) -> Result<String> {
    let name = value.rsplit('/').next().unwrap_or(value).to_lowercase();
    ensure!(
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)),
        "not a project name: {value:?}"
    );
    Ok(name)
}

pub fn new_lease(project: &str, share: u32, length: &str, note: Option<String>) -> Result<Lease> {
    ensure!(
        (2..=MAX_SHARE).contains(&share),
        "--share must be between 2 and {MAX_SHARE}"
    );
    let seconds = crate::agent::window_seconds(length)
        .context("--for must look like 30m or 2h")?
        .context("a lease must end")?;
    ensure!(
        seconds <= MAX_LEASE_S,
        "a lease lasts at most 12h; renew it"
    );
    Ok(Lease {
        project: project_name(project)?,
        share,
        expires_at: now() + seconds,
        note,
    })
}

fn share_of(leases: &[Lease], project: &str) -> u32 {
    leases
        .iter()
        .find(|lease| lease.project == project)
        .map_or(1, |lease| lease.share)
}

/// The weight of each busy runner, from (runner, repo) pairs.
pub fn runner_weights(busy: &[(String, String)], leases: &[Lease]) -> HashMap<String, u32> {
    let mut count: HashMap<&str, u32> = HashMap::new();
    for (_, repo) in busy {
        *count.entry(repo).or_default() += 1;
    }
    busy.iter()
        .map(|(name, repo)| {
            let project = project_name(repo).unwrap_or_default();
            let total = RUNNER_WEIGHT_PER_SHARE * share_of(leases, &project);
            (name.clone(), (total / count[repo.as_str()]).max(1))
        })
        .collect()
}

/// The slice for a project, from a template such as `heavy-{project}.slice`.
/// systemd reads each `-` in a slice name as a level of nesting, which would put
/// the weight on the wrong level, so the project's own become `_`.
pub fn slice_name(template: &str, project: &str) -> String {
    let safe: String = project
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    template.replace("{project}", &safe)
}

/// Keep the kernel's weights in step with the leases and the running jobs.
pub async fn applier(app: Arc<App>) {
    let mut slices: HashMap<String, u32> = HashMap::new();
    loop {
        let rows = app.store.lock().unwrap().leases();
        let ts = now();
        let (active, ended): (Vec<Lease>, Vec<Lease>) =
            rows.into_iter().partition(|lease| lease.expires_at > ts);
        for (kind, id, weight) in app.stale_runner_weights(&active) {
            // Not awaited: docker can stall for minutes under I/O load.
            let app = app.clone();
            tokio::spawn(async move {
                if let Err(e) = kind.set_cpu_weight(&id, weight).await {
                    app.log("warn", "lease", &format!("could not set CPU weight: {e}"));
                }
            });
        }
        for lease in &active {
            if slices.get(&lease.project) != Some(&lease.share) {
                set_slice(&app, &lease.project, lease.share).await;
                slices.insert(lease.project.clone(), lease.share);
                app.log(
                    "info",
                    "lease",
                    &format!(
                        "{} has {}x CPU for {:.0}m{}",
                        lease.project,
                        lease.share,
                        ((lease.expires_at - ts) / 60.0).ceil(),
                        lease
                            .note
                            .as_deref()
                            .map(|note| format!(": {note}"))
                            .unwrap_or_default()
                    ),
                );
            }
        }
        for lease in ended {
            set_slice(&app, &lease.project, 1).await;
            slices.remove(&lease.project);
            app.store.lock().unwrap().forget_ended_lease(&lease);
            app.log("info", "lease", &format!("{}'s lease ended", lease.project));
        }
        tokio::time::sleep(APPLY_EVERY).await;
    }
}

async fn set_slice(app: &Arc<App>, project: &str, share: u32) {
    let Some(template) = &app.config.lease_slice else {
        return;
    };
    let slice = slice_name(template, project);
    let weight = format!("CPUWeight={}", SLICE_WEIGHT_PER_SHARE * share);
    let argv = [
        "systemctl",
        "--user",
        "set-property",
        "--runtime",
        &slice,
        &weight,
    ];
    if let Err(e) = crate::runtime::run(&argv).await {
        app.log("warn", "lease", &format!("{slice}: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(project: &str, share: u32) -> Lease {
        Lease {
            project: project.into(),
            share,
            expires_at: 0.0,
            note: None,
        }
    }

    fn busy(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, repo)| (name.to_string(), repo.to_string()))
            .collect()
    }

    #[test]
    fn busy_projects_split_evenly_however_many_runners_each_has() {
        let weights = runner_weights(
            &busy(&[
                ("a1", "me/a"),
                ("a2", "me/a"),
                ("a3", "me/a"),
                ("b1", "me/b"),
            ]),
            &[],
        );
        assert_eq!(weights["a1"] + weights["a2"] + weights["a3"], 498);
        assert_eq!(weights["b1"], 500);
    }

    #[test]
    fn a_lease_multiplies_the_projects_total() {
        let weights = runner_weights(
            &busy(&[("a1", "me/a"), ("a2", "me/a"), ("b1", "me/b")]),
            &[lease("a", 3), lease("idle", 10)],
        );
        assert_eq!(weights["a1"] + weights["a2"], 3 * weights["b1"]);
    }

    #[test]
    fn slices_never_nest_by_project_name() {
        assert_eq!(
            slice_name("heavy-{project}.slice", "pro-disc-fantasy"),
            "heavy-pro_disc_fantasy.slice"
        );
    }

    #[test]
    fn leases_are_bounded() {
        assert_eq!(project_name("me/Site").unwrap(), "site");
        assert!(project_name("a b").is_err());
        assert!(new_lease("a", 3, "2h", None).is_ok());
        assert!(new_lease("a", 3, "all", None).is_err());
        assert!(new_lease("a", 3, "2d", None).is_err());
        assert!(new_lease("a", 11, "1h", None).is_err());
    }
}
