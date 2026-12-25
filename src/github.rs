//! GitHub REST client. Calls are event-driven (spawn, busy transition,
//! startup sweep, daily staleness check) plus the scheduler's slow
//! queued-jobs poll for repos that can burst; listening runners hear about
//! jobs over their own long-poll to GitHub's broker. That poll sends the last
//! answer's ETag: an unchanged answer is a 304, which GitHub doesn't count
//! against the hourly request limit.

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use tokio::sync::Mutex;

const API: &str = "https://api.github.com";

pub struct GitHub {
    client: reqwest::Client,
    api: String,
    auth_source: String,
    token: Mutex<Option<String>>,
    /// The queued-jobs poll's last answers, per repo and then per URL.
    polled: Mutex<HashMap<String, Answers>>,
    /// Set when GitHub refuses a request over its limits: no polling until then.
    limited_until: std::sync::Mutex<Option<Instant>>,
}

type Answers = HashMap<String, Answer>;

struct Answer {
    etag: String,
    body: Value,
}

enum Reply {
    Unchanged,
    Body { etag: Option<String>, value: Value },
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
            api: API.to_string(),
            auth_source: auth_source.to_string(),
            token: Mutex::new(None),
            polled: Mutex::new(HashMap::new()),
            limited_until: std::sync::Mutex::new(None),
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
        match self.send(method, url, body, None).await? {
            Reply::Body { value, .. } => Ok(value),
            Reply::Unchanged => bail!("{url} answered 304 to an unconditional request"),
        }
    }

    async fn send(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<Value>,
        etag: Option<&str>,
    ) -> Result<Reply> {
        for attempt in 0..2 {
            let token = self.token().await?;
            let mut req = self
                .client
                .request(method.clone(), format!("{}{url}", self.api))
                .bearer_auth(&token)
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28");
            if let Some(ref b) = body {
                req = req.json(b);
            }
            if let Some(etag) = etag {
                req = req.header("If-None-Match", etag);
            }
            let resp = req.send().await?;
            let status = resp.status();
            // Token may have been rotated (e.g. `gh auth refresh`) — re-resolve once.
            if status == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                *self.token.lock().await = None;
                continue;
            }
            if status == reqwest::StatusCode::NOT_MODIFIED {
                return Ok(Reply::Unchanged);
            }
            if status == reqwest::StatusCode::NO_CONTENT {
                return Ok(Reply::Body {
                    etag: None,
                    value: Value::Null,
                });
            }
            let etag = resp
                .headers()
                .get("etag")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let headers = resp.headers().clone();
            let value: Value = resp.json().await.unwrap_or(Value::Null);
            if let Some(wait) = limit_wait(status, &headers, &value) {
                *self.limited_until.lock().unwrap() = Some(Instant::now() + wait);
            }
            if status.is_client_error() || status.is_server_error() {
                bail!("{method} {url} -> {status}: {value}");
            }
            return Ok(Reply::Body { etag, value });
        }
        unreachable!()
    }

    async fn get(&self, url: &str) -> Result<Value> {
        self.request(reqwest::Method::GET, url, None).await
    }

    /// How much longer GitHub asked us to hold off, if it did.
    pub fn limited_for(&self) -> Option<Duration> {
        let until = (*self.limited_until.lock().unwrap())?;
        until
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
    }

    /// GET through `last`, the previous poll's answers, moving the one used into
    /// `now`: what a poll doesn't ask for again (a finished run's jobs) is dropped.
    /// A request that fails leaves its earlier answer in `last`.
    async fn get_polled(
        &self,
        url: String,
        last: &mut Answers,
        now: &mut Answers,
    ) -> Result<Value> {
        if let Some(left) = self.limited_for() {
            bail!("over GitHub's request limit for {} s more", left.as_secs());
        }
        let etag = last.get(&url).map(|answer| answer.etag.as_str());
        let answer = match self.send(reqwest::Method::GET, &url, None, etag).await? {
            Reply::Unchanged => last.remove(&url).context("304 without an earlier answer")?,
            Reply::Body {
                etag: Some(etag),
                value: body,
            } => Answer { etag, body },
            Reply::Body { etag: None, value } => return Ok(value),
        };
        let body = answer.body.clone();
        now.insert(url, answer);
        Ok(body)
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
        let mut last = self.polled.lock().await.remove(repo).unwrap_or_default();
        let mut now = Answers::new();
        let count = self
            .count_queued_since(repo, our_labels, &mut last, &mut now)
            .await;
        if count.is_err() {
            // Keep every earlier answer, so the next poll isn't a full one.
            last.extend(now);
            now = last;
        }
        self.polled.lock().await.insert(repo.to_string(), now);
        count
    }

    async fn count_queued_since(
        &self,
        repo: &str,
        our_labels: &[String],
        last: &mut Answers,
        now: &mut Answers,
    ) -> Result<u32> {
        let mut count = 0u32;
        for status in ["queued", "in_progress"] {
            let runs = self
                .get_polled(
                    format!("/repos/{repo}/actions/runs?status={status}&per_page=10"),
                    last,
                    now,
                )
                .await?;
            for run in runs["workflow_runs"].as_array().into_iter().flatten() {
                let run_id = run["id"].as_i64().unwrap_or_default();
                let jobs = self
                    .get_polled(
                        format!(
                            "/repos/{repo}/actions/runs/{run_id}/jobs?filter=latest&per_page=100"
                        ),
                        last,
                        now,
                    )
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

/// How long to hold off after an answer, when it is GitHub refusing a request over
/// its limits: its Retry-After, else until the hourly limit resets if that is used
/// up, else the minute GitHub asks for after a secondary limit. A 403 for anything
/// else (a token without access) is not a limit.
fn limit_wait(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    body: &Value,
) -> Option<Duration> {
    let number = |name: &str| headers.get(name)?.to_str().ok()?.trim().parse::<u64>().ok();
    let too_many = status == reqwest::StatusCode::TOO_MANY_REQUESTS;
    if !too_many && status != reqwest::StatusCode::FORBIDDEN {
        return None;
    }
    let seconds = if let Some(after) = number("retry-after") {
        after
    } else if number("x-ratelimit-remaining") == Some(0) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        number("x-ratelimit-reset")?.saturating_sub(now) + 1
    } else if too_many
        || body["message"]
            .as_str()
            .is_some_and(|text| text.to_lowercase().contains("rate limit"))
    {
        60
    } else {
        return None;
    };
    Some(Duration::from_secs(seconds.clamp(1, 3600)))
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
    use super::*;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode, Uri};
    use axum::response::{IntoResponse, Response};
    use std::sync::{Arc, Mutex as StdMutex};

    /// A stand-in for GitHub: one body per path, its ETag the body itself.
    #[derive(Default)]
    struct Fake {
        bodies: HashMap<String, Value>,
        /// (url, status answered)
        answered: Vec<(String, u16)>,
        /// Refuse this URL, with this Retry-After.
        refuse: Option<(String, u64)>,
    }

    async fn answer(
        State(fake): State<Arc<StdMutex<Fake>>>,
        headers: HeaderMap,
        uri: Uri,
    ) -> Response {
        let mut fake = fake.lock().unwrap();
        let url = uri.to_string();
        if let Some((_, after)) = fake.refuse.clone().filter(|(refused, _)| *refused == url) {
            fake.answered.push((url, 429));
            let after = [("retry-after", after.to_string())];
            return (StatusCode::TOO_MANY_REQUESTS, after, "{}").into_response();
        }
        let body = fake.bodies.get(&url).cloned().unwrap_or(json!({}));
        let etag = format!("\"{}\"", body.to_string().replace('"', "'"));
        let same = headers.get("if-none-match").and_then(|v| v.to_str().ok()) == Some(&etag);
        let status = if same {
            StatusCode::NOT_MODIFIED
        } else {
            StatusCode::OK
        };
        fake.answered.push((url, status.as_u16()));
        let body = if same {
            String::new()
        } else {
            body.to_string()
        };
        (status, [("etag", etag)], body).into_response()
    }

    #[tokio::test]
    async fn an_unchanged_poll_is_conditional_and_counts_the_same() {
        const QUEUED: &str = "/repos/o/r/actions/runs?status=queued&per_page=10";
        const RUNNING: &str = "/repos/o/r/actions/runs?status=in_progress&per_page=10";
        const JOBS: &str = "/repos/o/r/actions/runs/7/jobs?filter=latest&per_page=100";
        let fake = Arc::new(StdMutex::new(Fake::default()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new()
            .fallback(answer)
            .with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let mut github = GitHub::new("unused");
        github.api = api;
        github.token = Mutex::new(Some("token".into()));
        let labels = ["self-hosted".to_string()];
        let poll = || async {
            fake.lock().unwrap().answered.clear();
            let count = github.count_queued_jobs("o/r", &labels).await.unwrap();
            let answered = fake.lock().unwrap().answered.clone();
            (count, answered)
        };
        let set = |url: &str, body: Value| {
            fake.lock().unwrap().bodies.insert(url.to_string(), body);
        };
        let job = |status: &str| json!({"status": status, "labels": ["self-hosted"]});

        set(QUEUED, json!({"workflow_runs": []}));
        set(RUNNING, json!({"workflow_runs": [{"id": 7}]}));
        set(JOBS, json!({"jobs": [job("queued"), job("in_progress")]}));
        let all = |status: [u16; 3]| {
            vec![
                (QUEUED.to_string(), status[0]),
                (RUNNING.to_string(), status[1]),
                (JOBS.to_string(), status[2]),
            ]
        };
        assert_eq!(poll().await, (1, all([200, 200, 200])));
        assert_eq!(poll().await, (1, all([304, 304, 304])));

        // GitHub refuses part of a poll: no more requests until it says so, and the
        // earlier answers are still there for the poll after that.
        fake.lock().unwrap().refuse = Some((RUNNING.to_string(), 30));
        assert!(github.count_queued_jobs("o/r", &labels).await.is_err());
        let left = github.limited_for().unwrap().as_secs();
        assert!((28..=30).contains(&left), "{left}");
        fake.lock().unwrap().answered.clear();
        assert!(github.count_queued_jobs("o/r", &labels).await.is_err());
        assert_eq!(fake.lock().unwrap().answered, vec![]);
        fake.lock().unwrap().refuse = None;
        *github.limited_until.lock().unwrap() = None;
        assert_eq!(poll().await, (1, all([304, 304, 304])));

        // A second job is queued: only the changed answer is sent again.
        set(JOBS, json!({"jobs": [job("queued"), job("queued")]}));
        assert_eq!(poll().await, (2, all([304, 304, 200])));

        // The run ends, and its jobs' answer is forgotten.
        set(RUNNING, json!({"workflow_runs": []}));
        assert_eq!(poll().await.0, 0);
        assert!(!github.polled.lock().await["o/r"].contains_key(JOBS));
    }

    #[test]
    fn waits_as_long_as_github_asks_and_only_for_its_limits() {
        let wait = |status: u16, headers: &[(&'static str, String)], message: &str| {
            let mut map = reqwest::header::HeaderMap::new();
            for (name, value) in headers {
                map.insert(*name, value.parse().unwrap());
            }
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            limit_wait(status, &map, &json!({"message": message})).map(|wait| wait.as_secs())
        };
        let reset = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 600;
        let used_up = [
            ("x-ratelimit-remaining", "0".to_string()),
            ("x-ratelimit-reset", reset.to_string()),
        ];
        assert_eq!(wait(429, &[("retry-after", "17".into())], ""), Some(17));
        let hourly = wait(403, &used_up, "API rate limit exceeded").unwrap();
        assert!((599..=601).contains(&hourly), "{hourly}");
        let secondary = "You have exceeded a secondary rate limit";
        assert_eq!(wait(403, &[], secondary), Some(60));
        assert_eq!(wait(429, &[], ""), Some(60));
        let plenty = [("x-ratelimit-remaining", "4000".to_string())];
        assert_eq!(wait(403, &plenty, "Resource not accessible"), None);
        assert_eq!(wait(200, &used_up, ""), None);
        assert_eq!(wait(500, &[], ""), None);
    }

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
