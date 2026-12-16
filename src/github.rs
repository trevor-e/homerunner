//! GitHub REST client. Calls are event-driven (spawn, busy transition,
//! startup sweep, daily staleness check) plus the scheduler's slow
//! queued-jobs poll for repos that can burst; listening runners hear about
//! jobs over their own long-poll to GitHub's broker.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use tokio::sync::Mutex;

const API: &str = "https://api.github.com";

pub struct GitHub {
    client: reqwest::Client,
    auth_source: String,
    token: Mutex<Option<String>>,
}

async fn resolve_token(source: &str) -> Result<String> {
    if source == "gh" {
        let out = tokio::process::Command::new("gh")
            .args(["auth", "token"])
            .output()
            .await
            .context("failed to run `gh auth token`")?;
        if !out.status.success() {
            bail!(
                "`gh auth token` failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    if let Some(var) = source.strip_prefix("env:") {
        return std::env::var(var).map_err(|_| anyhow!("env var {var} is empty"));
    }
    if let Some(path) = source.strip_prefix("file:") {
        let path = crate::config::expand_tilde(path);
        return Ok(std::fs::read_to_string(path)?.trim().to_string());
    }
    bail!("unknown auth source: {source}")
}

impl GitHub {
    pub fn new(auth_source: &str) -> Self {
        Self {
            client: reqwest::Client::builder()
                .user_agent("homerunner")
                .build()
                .expect("reqwest client"),
            auth_source: auth_source.to_string(),
            token: Mutex::new(None),
        }
    }

    async fn token(&self) -> Result<String> {
        let mut guard = self.token.lock().await;
        if guard.is_none() {
            *guard = Some(resolve_token(&self.auth_source).await?);
        }
        Ok(guard.clone().unwrap())
    }

    async fn request(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        for attempt in 0..2 {
            let token = self.token().await?;
            let mut req = self
                .client
                .request(method.clone(), format!("{API}{url}"))
                .bearer_auth(&token)
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28");
            if let Some(ref b) = body {
                req = req.json(b);
            }
            let resp = req.send().await?;
            let status = resp.status();
            // Token may have been rotated (e.g. `gh auth refresh`) — re-resolve once.
            if status == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                *self.token.lock().await = None;
                continue;
            }
            if status == reqwest::StatusCode::NO_CONTENT {
                return Ok(Value::Null);
            }
            let value: Value = resp.json().await.unwrap_or(Value::Null);
            if status.is_client_error() || status.is_server_error() {
                bail!("{method} {url} -> {status}: {value}");
            }
            return Ok(value);
        }
        unreachable!()
    }

    async fn get(&self, url: &str) -> Result<Value> {
        self.request(reqwest::Method::GET, url, None).await
    }

    /// Returns (runner_id, encoded_jit_config). The encoded config is
    /// credential material — pass it to the container env, never log it.
    pub async fn generate_jitconfig(
        &self,
        repo: &str,
        name: &str,
        labels: &[String],
    ) -> Result<(i64, String)> {
        let body = self
            .request(
                reqwest::Method::POST,
                &format!("/repos/{repo}/actions/runners/generate-jitconfig"),
                Some(json!({
                    "name": name,
                    // personal repos only have the default group
                    "runner_group_id": 1,
                    "labels": labels,
                    "work_folder": "_work",
                })),
            )
            .await?;
        let id = body["runner"]["id"].as_i64().context("no runner id")?;
        let cfg = body["encoded_jit_config"]
            .as_str()
            .context("no jit config")?;
        Ok((id, cfg.to_string()))
    }

    pub async fn list_runners(&self, repo: &str) -> Result<Vec<Value>> {
        let body = self
            .get(&format!("/repos/{repo}/actions/runners?per_page=100"))
            .await?;
        Ok(body["runners"].as_array().cloned().unwrap_or_default())
    }

    pub async fn delete_runner(&self, repo: &str, runner_id: i64) -> Result<()> {
        self.request(
            reqwest::Method::DELETE,
            &format!("/repos/{repo}/actions/runners/{runner_id}"),
            None,
        )
        .await?;
        Ok(())
    }

    /// Job enrichment after a runner turns busy: find the job assigned to it.
    /// Checks in-progress runs first, then recently-completed ones — a short
    /// job can finish before the API ever showed its run as in_progress.
    pub async fn find_job_by_runner(&self, repo: &str, runner_name: &str) -> Result<Option<Value>> {
        for status in ["in_progress", "completed"] {
            let runs = self
                .get(&format!(
                    "/repos/{repo}/actions/runs?status={status}&per_page=8"
                ))
                .await?;
            for run in runs["workflow_runs"].as_array().into_iter().flatten() {
                let run_id = run["id"].as_i64().unwrap_or_default();
                let jobs = self
                    .get(&format!(
                        "/repos/{repo}/actions/runs/{run_id}/jobs?per_page=100"
                    ))
                    .await?;
                for job in jobs["jobs"].as_array().into_iter().flatten() {
                    if job["runner_name"].as_str() == Some(runner_name) {
                        return Ok(Some(json!({
                            "job_id": job["id"],
                            "run_id": run_id,
                            "workflow": run["name"],
                            "job_name": job["name"],
                            "html_url": job["html_url"],
                            "head_branch": run["head_branch"],
                            "head_sha": run["head_sha"],
                            "title": run["display_title"],
                            "event": run["event"],
                        })));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Count queued jobs whose labels our runners satisfy. A run is only
    /// `queued` until its first job starts, so in_progress runs are scanned
    /// too. Used by the burst poller, never the warm path.
    pub async fn count_queued_jobs(&self, repo: &str, our_labels: &[String]) -> Result<u32> {
        let mut count = 0u32;
        for status in ["queued", "in_progress"] {
            let runs = self
                .get(&format!(
                    "/repos/{repo}/actions/runs?status={status}&per_page=10"
                ))
                .await?;
            for run in runs["workflow_runs"].as_array().into_iter().flatten() {
                let run_id = run["id"].as_i64().unwrap_or_default();
                let jobs = self
                    .get(&format!(
                        "/repos/{repo}/actions/runs/{run_id}/jobs?filter=latest&per_page=100"
                    ))
                    .await?;
                for job in jobs["jobs"].as_array().into_iter().flatten() {
                    let wants: Vec<&str> = job["labels"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|l| l.as_str())
                        .collect();
                    if job["status"].as_str() == Some("queued")
                        && !wants.is_empty()
                        && wants.iter().all(|l| our_labels.iter().any(|o| o == l))
                    {
                        count += 1;
                    }
                }
            }
        }
        Ok(count)
    }

    pub async fn latest_runner_release(&self) -> Result<String> {
        let body = self.get("/repos/actions/runner/releases/latest").await?;
        Ok(body["tag_name"]
            .as_str()
            .unwrap_or_default()
            .trim_start_matches('v')
            .to_string())
    }

    pub async fn rate_limit(&self) -> Result<Value> {
        let body = self.get("/rate_limit").await?;
        Ok(body["resources"]["core"].clone())
    }

    /// Every job of a workflow run, all attempts included.
    pub async fn run_jobs(&self, repo: &str, run_id: i64) -> Result<Vec<Value>> {
        let mut jobs = Vec::new();
        for page in 1.. {
            let body = self
                .get(&format!(
                    "/repos/{repo}/actions/runs/{run_id}/jobs?filter=all&per_page=100&page={page}"
                ))
                .await?;
            let batch = body["jobs"].as_array().cloned().unwrap_or_default();
            let done = batch.len() < 100;
            jobs.extend(batch);
            if done {
                break;
            }
        }
        Ok(jobs)
    }
}

/// Seconds since the epoch for a UTC time written `2026-12-15T06:24:43Z` (GitHub)
/// or `2026-12-15 06:24:43` (the runner's log lines).
pub fn parse_utc(text: &str) -> Option<f64> {
    let text = text.trim().trim_end_matches('Z');
    let (date, time) = text.split_once(['T', ' '])?;
    let mut date = date.splitn(3, '-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let mut time = time.splitn(3, ':').map(|part| part.parse::<f64>().ok());
    let (hour, minute, second) = (time.next()??, time.next()??, time.next()??);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0.0..24.0).contains(&hour)
        || !(0.0..60.0).contains(&minute)
        || !(0.0..61.0).contains(&second)
    {
        return None;
    }
    // Days from 1970-01-01 to the date (Howard Hinnant's days_from_civil).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days as f64 * 86_400.0 + hour * 3_600.0 + minute * 60.0 + second)
}

#[cfg(test)]
mod tests {
    use super::parse_utc;

    #[test]
    fn parses_github_and_runner_timestamps() {
        assert_eq!(parse_utc("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(parse_utc("2026-12-15T06:24:43Z"), Some(1_797_315_883.0));
        assert_eq!(parse_utc("2026-12-15 06:24:43"), Some(1_797_315_883.0));
        assert_eq!(parse_utc("2024-02-29T12:00:00Z"), Some(1_709_208_000.0));
        assert_eq!(parse_utc("not a time"), None);
        assert_eq!(parse_utc("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_utc("2026-12-01T24:00:00Z"), None);
        assert_eq!(parse_utc("2026-12-01TNaN:00:00Z"), None);
    }
}
