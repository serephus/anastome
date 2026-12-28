use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use octocrab::EncodingKey;
use octocrab::Octocrab;
use octocrab::models::{AppId, InstallationId};
use serde::Deserialize;
use sha2::Sha256;
use tokio::sync::Mutex;

use crate::config::Role;

const TOKEN_TTL: Duration = Duration::from_secs(50 * 60);

pub struct Github {
    app: Octocrab,
    app_id: u64,
    #[allow(dead_code)]
    key: EncodingKey,
    clients: Mutex<HashMap<u64, (Octocrab, Instant)>>,
    tokens: Mutex<HashMap<u64, (String, Instant)>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub login: String,
    pub id: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepoRef {
    pub full_name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Label {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BranchRef {
    pub sha: String,
    #[serde(rename = "ref")]
    pub r#ref: Option<String>,
    pub repo: Option<RepoRef>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    #[serde(default)]
    pub title: String,
    pub user: User,
    pub base: BranchRef,
    pub head: BranchRef,
    #[serde(default)]
    pub draft: bool,
    pub state: String,
    #[serde(default)]
    pub labels: Vec<Label>,
    #[serde(default)]
    pub mergeable: Option<bool>,
    #[serde(default)]
    pub merged: bool,
    pub merge_commit_sha: Option<String>,
    /// Whether the fork author allowed maintainers to push to the PR branch.
    #[serde(default)]
    pub maintainer_can_modify: bool,
}

impl PullRequest {
    pub fn labels(&self) -> Vec<String> {
        self.labels.iter().map(|label| label.name.clone()).collect()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Repository {
    pub id: u64,
    pub full_name: String,
    pub default_branch: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Content {
    pub content: String,
    pub encoding: String,
    pub sha: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CheckApp {
    pub slug: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CheckRun {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub head_sha: String,
    #[serde(default)]
    pub html_url: Option<String>,
    #[serde(default)]
    pub details_url: Option<String>,
    #[serde(default)]
    pub completed_at: Option<String>,
    #[serde(default)]
    pub app: Option<CheckApp>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CheckRuns {
    pub total_count: u64,
    pub check_runs: Vec<CheckRun>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreatedCheckRun {
    pub id: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreatedStatus {
    pub id: u64,
}

pub struct CheckRunSpec<'a> {
    pub owner: &'a str,
    pub repo: &'a str,
    pub name: &'a str,
    pub head_sha: &'a str,
    pub status: &'a str,
    pub details_url: Option<&'a str>,
    pub title: &'a str,
    pub summary: &'a str,
}

pub struct CheckRunUpdate<'a> {
    pub owner: &'a str,
    pub repo: &'a str,
    pub id: u64,
    pub status: &'a str,
    pub conclusion: Option<&'a str>,
    pub details_url: Option<&'a str>,
    pub title: &'a str,
    pub summary: &'a str,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WorkflowRun {
    pub id: u64,
    pub head_sha: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub html_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RunsPage {
    workflow_runs: Vec<WorkflowRun>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WorkflowDispatch {
    pub workflow_run_id: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Permission {
    pub permission: String,
    pub role_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MergeResponse {
    pub merged: bool,
    pub sha: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Installation {
    pub id: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct InstallationRepositories {
    repositories: Vec<Repository>,
}

#[derive(Clone, Deserialize)]
pub struct AccessToken {
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    Merged { sha: String },
    HeadMoved,
    Rejected { status: u16, message: String },
}

impl Github {
    pub fn new(app_id: u64, private_key_pem: &str) -> Result<Self> {
        let key = EncodingKey::from_rsa_pem(private_key_pem.as_bytes())
            .context("parse GitHub App private key")?;
        let app = Octocrab::builder()
            .app(AppId(app_id), key.clone())
            .build()
            .context("build GitHub App client")?;
        Ok(Self {
            app,
            app_id,
            key,
            clients: Mutex::new(HashMap::new()),
            tokens: Mutex::new(HashMap::new()),
        })
    }

    pub fn app_id(&self) -> u64 {
        self.app_id
    }

    pub async fn installation_id(&self, owner: &str, repo: &str) -> Result<u64> {
        let installation: Installation = self
            .app
            .get(format!("/repos/{owner}/{repo}/installation"), None::<&()>)
            .await
            .with_context(|| format!("get installation for {owner}/{repo}"))?;
        Ok(installation.id)
    }

    /// All installations of this App, across accounts.
    pub async fn installations(&self) -> Result<Vec<Installation>> {
        let mut out = Vec::new();
        let mut page = 1u32;
        loop {
            let mut params = HashMap::new();
            params.insert("per_page", "100".to_owned());
            params.insert("page", page.to_string());
            let batch: Vec<Installation> = self
                .app
                .get("/app/installations", Some(&params))
                .await
                .context("list App installations")?;
            let count = batch.len();
            out.extend(batch);
            if count < 100 || page >= 10 {
                break;
            }
            page += 1;
        }
        Ok(out)
    }

    /// Repositories visible to one installation.
    pub async fn installation_repositories(&self, installation_id: u64) -> Result<Vec<Repository>> {
        let client = self.client(installation_id).await?;
        let mut out = Vec::new();
        let mut page = 1u32;
        loop {
            let mut params = HashMap::new();
            params.insert("per_page", "100".to_owned());
            params.insert("page", page.to_string());
            let batch: InstallationRepositories = client
                .get("/installation/repositories", Some(&params))
                .await
                .with_context(|| format!("list repositories for installation {installation_id}"))?;
            let count = batch.repositories.len();
            out.extend(batch.repositories);
            if count < 100 || page >= 10 {
                break;
            }
            page += 1;
        }
        Ok(out)
    }

    async fn client(&self, installation_id: u64) -> Result<Octocrab> {
        let mut clients = self.clients.lock().await;
        if let Some((client, at)) = clients.get(&installation_id)
            && at.elapsed() < TOKEN_TTL
        {
            return Ok(client.clone());
        }
        let client = self
            .app
            .installation(InstallationId(installation_id))
            .with_context(|| format!("create client for installation {installation_id}"))?;
        clients.insert(installation_id, (client.clone(), Instant::now()));
        Ok(client)
    }

    /// Raw installation token for git operations.
    pub async fn token(&self, installation_id: u64) -> Result<String> {
        let mut tokens = self.tokens.lock().await;
        if let Some((token, at)) = tokens.get(&installation_id)
            && at.elapsed() < TOKEN_TTL
        {
            return Ok(token.clone());
        }
        let token: AccessToken = self
            .app
            .post(
                format!("/app/installations/{installation_id}/access_tokens"),
                None::<&()>,
            )
            .await
            .with_context(|| {
                format!("create installation token for installation {installation_id}")
            })?;
        tokens.insert(installation_id, (token.token.clone(), Instant::now()));
        Ok(token.token)
    }

    pub async fn repo(&self, installation_id: u64, owner: &str, repo: &str) -> Result<Repository> {
        let client = self.client(installation_id).await?;
        client
            .get(format!("/repos/{owner}/{repo}"), None::<&()>)
            .await
            .with_context(|| format!("get repository {owner}/{repo}"))
    }

    pub async fn file(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        path: &str,
        reference: &str,
    ) -> Result<Content> {
        let client = self.client(installation_id).await?;
        let mut params = HashMap::new();
        params.insert("ref", reference);
        client
            .get(
                format!("/repos/{owner}/{repo}/contents/{path}"),
                Some(&params),
            )
            .await
            .with_context(|| format!("get {path}@{reference} from {owner}/{repo}"))
    }

    pub async fn pull(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        number: u64,
    ) -> Result<PullRequest> {
        let client = self.client(installation_id).await?;
        client
            .get(format!("/repos/{owner}/{repo}/pulls/{number}"), None::<&()>)
            .await
            .with_context(|| format!("get pull {owner}/{repo}#{number}"))
    }

    pub async fn open_pulls(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        base: Option<&str>,
    ) -> Result<Vec<PullRequest>> {
        let client = self.client(installation_id).await?;
        let mut pulls = Vec::new();
        let mut page = 1u32;
        loop {
            let mut params = HashMap::new();
            params.insert("state", "open".to_owned());
            if let Some(base) = base {
                params.insert("base", base.to_owned());
            }
            params.insert("per_page", "100".to_owned());
            params.insert("page", page.to_string());
            let batch: Vec<PullRequest> = client
                .get(format!("/repos/{owner}/{repo}/pulls"), Some(&params))
                .await
                .with_context(|| {
                    format!(
                        "list open pulls for {owner}/{repo}{}",
                        base.map(|base| format!(" (base {base})"))
                            .unwrap_or_default()
                    )
                })?;
            let empty = batch.is_empty();
            pulls.extend(batch);
            if empty || pulls.len() >= 500 || page >= 5 {
                break;
            }
            page += 1;
        }
        Ok(pulls)
    }

    pub async fn permission(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        login: &str,
    ) -> Result<Option<Role>> {
        let client = self.client(installation_id).await?;
        let permission: Permission = client
            .get(
                format!("/repos/{owner}/{repo}/collaborators/{login}/permission"),
                None::<&()>,
            )
            .await
            .with_context(|| format!("get permission of {login} on {owner}/{repo}"))?;
        Ok(Role::from_github(
            &permission.permission,
            permission.role_name.as_deref(),
        ))
    }

    pub async fn dispatch(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        workflow: &str,
        reference: &str,
        inputs: &BTreeMap<String, String>,
    ) -> Result<Option<u64>> {
        let client = self.client(installation_id).await?;
        let body = dispatch_body(reference, inputs);
        let response: std::result::Result<WorkflowDispatch, octocrab::Error> = client
            .post(
                format!("/repos/{owner}/{repo}/actions/workflows/{workflow}/dispatches"),
                Some(&body),
            )
            .await;
        match response {
            Ok(response) => Ok(response.workflow_run_id),
            // GitHub has historically returned both 200 with a run id and 204
            // with an empty body for this endpoint. The run id is only a
            // convenience; the queue waits for checks on the tested SHA.
            Err(octocrab::Error::Json { .. }) => Ok(None),
            Err(err) => Err(anyhow::Error::new(err).context(format!(
                "dispatch workflow {workflow} on {owner}/{repo}@{reference}"
            ))),
        }
    }

    pub async fn workflow_run(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        run_id: u64,
    ) -> Result<WorkflowRun> {
        let client = self.client(installation_id).await?;
        client
            .get(
                format!("/repos/{owner}/{repo}/actions/runs/{run_id}"),
                None::<&()>,
            )
            .await
            .with_context(|| format!("get workflow run {run_id} in {owner}/{repo}"))
    }

    pub async fn latest_run_for(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        branch: &str,
        head_sha: &str,
    ) -> Result<Option<WorkflowRun>> {
        let client = self.client(installation_id).await?;
        let mut params = HashMap::new();
        params.insert("branch", branch.to_owned());
        params.insert("event", "workflow_dispatch".to_owned());
        params.insert("per_page", "20".to_owned());
        let page: RunsPage = client
            .get(format!("/repos/{owner}/{repo}/actions/runs"), Some(&params))
            .await
            .with_context(|| {
                format!("list workflow runs for {owner}/{repo}@{branch} ({head_sha})")
            })?;
        Ok(page
            .workflow_runs
            .into_iter()
            .find(|run| run.head_sha == head_sha))
    }

    pub async fn checks(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        sha: &str,
    ) -> Result<Vec<CheckRun>> {
        let client = self.client(installation_id).await?;
        let mut out = Vec::new();
        for page in 1..=10u32 {
            let mut params = HashMap::new();
            params.insert("per_page", "100".to_owned());
            params.insert("page", page.to_string());
            let checks: CheckRuns = client
                .get(
                    format!("/repos/{owner}/{repo}/commits/{sha}/check-runs"),
                    Some(&params),
                )
                .await
                .with_context(|| format!("list check runs for {sha} in {owner}/{repo}"))?;
            let count = checks.check_runs.len();
            let total = checks.total_count as usize;
            out.extend(checks.check_runs);
            if count < 100 || out.len() >= total {
                break;
            }
        }
        Ok(out)
    }

    pub async fn create_check_run(
        &self,
        installation_id: u64,
        run: &CheckRunSpec<'_>,
    ) -> Result<u64> {
        let client = self.client(installation_id).await?;
        let mut body = serde_json::json!({
            "name": run.name,
            "head_sha": run.head_sha,
            "status": run.status,
            "output": {
                "title": redact_secrets(run.title),
                "summary": redact_secrets(run.summary),
            },
        });
        if let Some(details_url) = run.details_url {
            body["details_url"] = serde_json::Value::String(details_url.to_owned());
        }
        let created: CreatedCheckRun = client
            .post(
                format!("/repos/{}/{}/check-runs", run.owner, run.repo),
                Some(&body),
            )
            .await
            .with_context(|| {
                format!(
                    "create check run {} on {} in {}/{}",
                    run.name, run.head_sha, run.owner, run.repo
                )
            })?;
        Ok(created.id)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_status(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        sha: &str,
        context: &str,
        state: &str,
        target_url: Option<&str>,
        description: &str,
    ) -> Result<u64> {
        let client = self.client(installation_id).await?;
        let mut body = serde_json::json!({
            "state": state,
            "context": context,
            "description": description,
        });
        if let Some(target_url) = target_url {
            body["target_url"] = serde_json::Value::String(target_url.to_owned());
        }
        let created: CreatedStatus = client
            .post(format!("/repos/{owner}/{repo}/statuses/{sha}"), Some(&body))
            .await
            .with_context(|| format!("create status {context} on {sha} in {owner}/{repo}"))?;
        Ok(created.id)
    }

    pub async fn update_check_run(
        &self,
        installation_id: u64,
        run: &CheckRunUpdate<'_>,
    ) -> Result<()> {
        let client = self.client(installation_id).await?;
        let mut body = serde_json::json!({
            "status": run.status,
            "output": {
                "title": redact_secrets(run.title),
                "summary": redact_secrets(run.summary),
            },
        });
        if let Some(conclusion) = run.conclusion {
            body["conclusion"] = serde_json::Value::String(conclusion.to_owned());
        }
        if let Some(details_url) = run.details_url {
            body["details_url"] = serde_json::Value::String(details_url.to_owned());
        }
        let _: serde_json::Value = client
            .patch(
                format!("/repos/{}/{}/check-runs/{}", run.owner, run.repo, run.id),
                Some(&body),
            )
            .await
            .with_context(|| {
                format!("update check run {} in {}/{}", run.id, run.owner, run.repo)
            })?;
        Ok(())
    }

    pub async fn merge(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        number: u64,
        head_sha: &str,
    ) -> Result<MergeOutcome> {
        let client = self.client(installation_id).await?;
        let body = serde_json::json!({ "merge_method": "merge", "sha": head_sha });
        let response: Result<MergeResponse, octocrab::Error> = client
            .put(
                format!("/repos/{owner}/{repo}/pulls/{number}/merge"),
                Some(&body),
            )
            .await;
        match response {
            Ok(response) if response.merged => {
                let sha = response
                    .sha
                    .context("merged response without merge commit sha")?;
                Ok(MergeOutcome::Merged { sha })
            }
            Ok(response) => Ok(MergeOutcome::Rejected {
                status: 0,
                message: response.message.unwrap_or_default(),
            }),
            Err(octocrab::Error::GitHub { source, .. }) => {
                let status = source.status_code.as_u16();
                match status {
                    409 => Ok(MergeOutcome::HeadMoved),
                    // A conflict is the author's to fix; anything else
                    // (401/403/404/429/5xx) is infrastructure and must not
                    // permanently fail the PR.
                    405 | 422 => Ok(MergeOutcome::Rejected {
                        status,
                        message: source.message.clone(),
                    }),
                    _ => Err(anyhow::anyhow!(
                        "merge {owner}/{repo}#{number} failed (HTTP {status}): {}",
                        source.message
                    )),
                }
            }
            Err(err) => Err(err.into()),
        }
    }

    pub async fn comment(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        number: u64,
        body: &str,
    ) -> Result<u64> {
        #[derive(Deserialize)]
        struct Comment {
            id: u64,
        }
        let client = self.client(installation_id).await?;
        let payload = serde_json::json!({ "body": redact_secrets(body) });
        let comment: Comment = client
            .post(
                format!("/repos/{owner}/{repo}/issues/{number}/comments"),
                Some(&payload),
            )
            .await
            .with_context(|| format!("comment on {owner}/{repo}#{number}"))?;
        Ok(comment.id)
    }

    pub async fn delete_comment(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        comment_id: u64,
    ) -> Result<()> {
        let client = self.client(installation_id).await?;
        let url =
            format!("https://api.github.com/repos/{owner}/{repo}/issues/comments/{comment_id}");
        let response = client._delete(url, None::<&()>).await?;
        let status = response.status();
        if status.as_u16() == 404 || status.is_success() {
            return Ok(());
        }
        bail!("delete comment {comment_id} in {owner}/{repo} failed ({status})");
    }

    /// Delete a branch (`refs/heads/<branch>`). Missing branches are already in
    /// the desired state: GitHub reports a missing ref as 404 or 422.
    pub async fn delete_branch(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        branch: &str,
    ) -> Result<()> {
        let client = self.client(installation_id).await?;
        let url = format!("https://api.github.com/repos/{owner}/{repo}/git/refs/heads/{branch}");
        let response = client._delete(url, None::<&()>).await?;
        let status = response.status();
        if matches!(status.as_u16(), 404 | 422) || status.is_success() {
            return Ok(());
        }
        bail!("delete branch {branch} in {owner}/{repo} failed ({status})");
    }

    /// Create a repository label. An existing label (HTTP 422) is fine: the
    /// managed labels are created lazily and may already exist.
    pub async fn ensure_label(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        name: &str,
        color: &str,
        description: &str,
    ) -> Result<()> {
        let client = self.client(installation_id).await?;
        let payload = serde_json::json!({
            "name": name,
            "color": color,
            "description": description,
        });
        let response = client
            ._post(
                format!("https://api.github.com/repos/{owner}/{repo}/labels"),
                Some(&payload),
            )
            .await
            .with_context(|| format!("create label `{name}` on {owner}/{repo}"))?;
        let status = response.status();
        if status.is_success() || status.as_u16() == 422 {
            return Ok(());
        }
        bail!("create label `{name}` on {owner}/{repo} failed ({status})");
    }

    pub async fn add_labels(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        number: u64,
        labels: &[String],
    ) -> Result<()> {
        let client = self.client(installation_id).await?;
        let payload = serde_json::json!({ "labels": labels });
        let response = client
            ._post(
                format!("https://api.github.com/repos/{owner}/{repo}/issues/{number}/labels"),
                Some(&payload),
            )
            .await
            .with_context(|| format!("add labels to {owner}/{repo}#{number}"))?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        bail!(
            "add labels {} to {owner}/{repo}#{number} failed ({status})",
            labels.join(", ")
        );
    }

    /// Remove a label from an issue. A label that is not present (HTTP 404) is
    /// already in the desired state.
    pub async fn remove_label(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        number: u64,
        label: &str,
    ) -> Result<()> {
        let client = self.client(installation_id).await?;
        let url =
            format!("https://api.github.com/repos/{owner}/{repo}/issues/{number}/labels/{label}");
        let response = client._delete(url, None::<&()>).await?;
        let status = response.status();
        if status.as_u16() == 404 || status.is_success() {
            return Ok(());
        }
        bail!("remove label `{label}` from {owner}/{repo}#{number} failed ({status})");
    }
}

fn dispatch_body(reference: &str, inputs: &BTreeMap<String, String>) -> serde_json::Value {
    let mut body = serde_json::json!({ "ref": reference });
    if !inputs.is_empty() {
        body["inputs"] = serde_json::json!(inputs);
    }
    body
}

/// Inputs declared under `on.workflow_dispatch.inputs`. GitHub rejects a
/// dispatch that sends any input the workflow does not declare.
pub fn declared_dispatch_inputs(yaml: &str) -> Result<Vec<String>> {
    let value: serde_json::Value = serde_norway::from_str(yaml).context("parse workflow YAML")?;
    let on = value.get("on").or_else(|| value.get("true"));
    let Some(inputs) = on
        .and_then(|on| on.get("workflow_dispatch"))
        .and_then(|dispatch| dispatch.get("inputs"))
        .and_then(|inputs| inputs.as_object())
    else {
        return Ok(Vec::new());
    };
    Ok(inputs.keys().cloned().collect())
}

pub fn verify_signature(secret: &[u8], body: &[u8], header: &str) -> bool {
    let Some(hex_signature) = header.strip_prefix("sha256=") else {
        return false;
    };
    let Ok(expected) = hex::decode(hex_signature) else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

/// Render an error with its full causal chain.
///
/// `octocrab` renders every GitHub API failure as the single word `GitHub`,
/// dropping the status code entirely; the API message only appears as the
/// error's source. Expand those entries so a logged error says what GitHub
/// actually rejected.
pub fn error_chain(err: &anyhow::Error) -> String {
    let mut rendered = String::new();
    for cause in err.chain() {
        if !rendered.is_empty() {
            rendered.push_str(": ");
        }
        match cause.downcast_ref::<octocrab::Error>() {
            Some(octocrab::Error::GitHub { source, .. }) => {
                let status = source.status_code.as_u16();
                rendered.push_str(&format!("GitHub API error (HTTP {status})"));
                if matches!(status, 403 | 429)
                    && let Some(reset) = source.rate_limit_reset
                {
                    rendered.push_str(&format!(", rate limit resets at {reset}"));
                }
            }
            _ => rendered.push_str(&cause.to_string()),
        }
    }
    redact_secrets(&rendered)
}

/// Mask credential-shaped substrings before text reaches a log or a comment.
///
/// Error messages should never contain a token, but this is the last line of
/// defence: a future error path (for example one that embeds a command line or
/// a URL) must not be able to publish credentials.
pub(crate) fn redact_secrets(text: &str) -> String {
    if text.contains("PRIVATE KEY") {
        return "<redacted: possible private key material>".to_owned();
    }

    let mut text = text.to_owned();
    // Values of these markers can contain spaces, so hide the rest of the line.
    for marker in [
        "http.extraheader=",
        "GIT_CONFIG_VALUE_",
        "GITHUB_TOKEN=",
        "GH_TOKEN=",
        "APP_PRIVATE_KEY=",
        "WEBHOOK_SECRET=",
    ] {
        redact_after(&mut text, marker, |c| c == '\n' || c == '\r');
    }
    for marker in [
        "AUTHORIZATION: basic ",
        "authorization: basic ",
        "Authorization: Bearer ",
        "authorization: Bearer ",
        "authorization: bearer ",
        "Bearer ",
        "bearer ",
        "x-access-token:",
    ] {
        redact_after(&mut text, marker, |c| {
            c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | ']')
        });
    }
    // GitHub tokens and JWTs: hide the run of token characters after the
    // recognizable prefix.
    for marker in ["ghs_", "ghu_", "gho_", "ghr_", "ghp_", "github_pat_", "eyJ"] {
        redact_after(&mut text, marker, |c| {
            !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '=' | '/' | '+'))
        });
    }
    text
}

fn redact_after(text: &mut String, marker: &str, stop: impl Fn(char) -> bool) {
    let mut search = 0;
    while let Some(relative) = text[search..].find(marker) {
        let start = search + relative + marker.len();
        let end = text[start..]
            .find(&stop)
            .map(|offset| start + offset)
            .unwrap_or(text.len());
        if end > start {
            text.replace_range(start..end, "<redacted>");
        }
        search = start + "<redacted>".len();
    }
}

/// HTTP status of the first GitHub API error in the chain, if any.
pub fn error_status(err: &anyhow::Error) -> Option<u16> {
    err.chain()
        .find_map(|cause| match cause.downcast_ref::<octocrab::Error>() {
            Some(octocrab::Error::GitHub { source, .. }) => Some(source.status_code.as_u16()),
            _ => None,
        })
}

/// Epoch seconds at which GitHub says the rate limit resets, if this error is
/// a rate-limit rejection.
///
/// A bare `403` is not enough: it also means "resource not accessible by
/// integration". Only a `403` whose message mentions the rate limit (or a
/// `429`) is treated as throttling.
pub fn error_rate_limit_reset(err: &anyhow::Error) -> Option<u64> {
    rate_limit(err).and_then(|source| source.rate_limit_reset)
}

/// Whether the first GitHub API error in the chain is a rate-limit rejection.
pub fn is_rate_limited(err: &anyhow::Error) -> bool {
    rate_limit(err).is_some()
}

fn rate_limit(err: &anyhow::Error) -> Option<&octocrab::GitHubError> {
    err.chain()
        .find_map(|cause| match cause.downcast_ref::<octocrab::Error>() {
            Some(octocrab::Error::GitHub { source, .. })
                if source.status_code.as_u16() == 429
                    || (source.status_code.as_u16() == 403
                        && source.message.to_ascii_lowercase().contains("rate limit")) =>
            {
                Some(source.as_ref())
            }
            _ => None,
        })
}

pub fn decode_content(content: &Content) -> Result<String> {
    if content.encoding != "base64" {
        bail!("unsupported content encoding {}", content.encoding);
    }
    let cleaned: String = content
        .content
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(cleaned)
        .context("decode GitHub content")?;
    String::from_utf8(bytes).context("content is not UTF-8")
}

pub type SharedGithub = Arc<Github>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_webhook_signature() {
        let secret = b"hunter2";
        let body = br#"{"action":"created"}"#;
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(body);
        let header = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));

        assert!(verify_signature(secret, body, &header));
        assert!(!verify_signature(secret, b"{}", &header));
        assert!(!verify_signature(secret, body, "sha256=00"));
        assert!(!verify_signature(secret, body, "nope"));
    }

    #[test]
    fn dispatch_body_includes_inputs_only_when_present() {
        let empty = BTreeMap::new();
        assert_eq!(
            dispatch_body("feature", &empty),
            serde_json::json!({ "ref": "feature" })
        );
        let inputs = BTreeMap::from([("title".to_owned(), "Add thing".to_owned())]);
        assert_eq!(
            dispatch_body("feature", &inputs),
            serde_json::json!({ "ref": "feature", "inputs": { "title": "Add thing" } })
        );
    }

    #[test]
    fn parses_declared_workflow_dispatch_inputs() {
        let yaml = r#"
name: CI
on:
  workflow_dispatch:
    inputs:
      title:
        type: string
      commit_message:
        type: string
jobs: {}
"#;
        let mut names = declared_dispatch_inputs(yaml).unwrap();
        names.sort();
        assert_eq!(names, vec!["commit_message", "title"]);

        assert!(
            declared_dispatch_inputs("on:\n  workflow_dispatch:\njobs: {}\n")
                .unwrap()
                .is_empty()
        );
        assert!(
            declared_dispatch_inputs("on: push\njobs: {}\n")
                .unwrap()
                .is_empty()
        );
        assert!(declared_dispatch_inputs("on: [\n").is_err());
    }

    #[test]
    fn renders_full_error_chain() {
        let err = anyhow::anyhow!("boom")
            .context("request failed")
            .context("reconcile failed");
        assert_eq!(error_chain(&err), "reconcile failed: request failed: boom");
    }

    #[test]
    fn error_chain_never_prints_tokens() {
        let err = anyhow::anyhow!("request failed with x-access-token:ghs_deadbeef");
        assert!(!error_chain(&err).contains("ghs_deadbeef"));
    }

    #[test]
    fn private_key_parse_errors_do_not_echo_the_key() {
        let key =
            "-----BEGIN PRIVATE KEY-----\ndo-not-log-this-material\n-----END PRIVATE KEY-----";
        let err = match Github::new(1, key) {
            Ok(_) => panic!("invalid key unexpectedly parsed"),
            Err(err) => err,
        };
        assert!(!error_chain(&err).contains("do-not-log-this-material"));
    }

    #[test]
    fn redacts_credentials_from_errors() {
        let header = "push failed: http.extraheader=AUTHORIZATION: basic \
                      eC1hY2Nlc3MtdG9rZW46Z2hzX2FiYw==\nremote: rejected";
        let redacted = redact_secrets(header);
        assert!(!redacted.contains("eC1hY2Nlc3MtdG9rZW46Z2hzX2FiYw"));
        assert!(redacted.contains("<redacted>"));
        assert!(redacted.contains("remote: rejected"));

        let token = redact_secrets("auth x-access-token:ghs_deadbeef failed");
        assert!(!token.contains("ghs_deadbeef"));

        let jwt = redact_secrets("jwt eyJhbGciOiJSUzI1NiJ9.payload.sig expired");
        assert!(!jwt.contains("eyJhbGciOiJSUzI1NiJ9"));

        let key = redact_secrets("-----BEGIN PRIVATE KEY-----\nMIIE...");
        assert_eq!(key, "<redacted: possible private key material>");

        let env = redact_secrets("GH_TOKEN=ghp_deadbeef\nnext line");
        assert!(!env.contains("ghp_deadbeef"));
        assert!(env.contains("next line"));

        let ordinary = "HTTP 403: Resource not accessible by integration";
        assert_eq!(redact_secrets(ordinary), ordinary);
    }

    #[test]
    fn decodes_base64_content() {
        let content = Content {
            content: "aGVsbG8K".into(),
            encoding: "base64".into(),
            sha: "x".into(),
        };
        assert_eq!(decode_content(&content).unwrap(), "hello\n");
    }
}
