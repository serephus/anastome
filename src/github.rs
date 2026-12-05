use std::collections::HashMap;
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
pub struct CheckRun {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub head_sha: String,
    #[serde(default)]
    pub html_url: Option<String>,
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

pub struct CheckRunSpec<'a> {
    pub owner: &'a str,
    pub repo: &'a str,
    pub name: &'a str,
    pub head_sha: &'a str,
    pub title: &'a str,
    pub summary: &'a str,
}

pub struct CheckRunUpdate<'a> {
    pub owner: &'a str,
    pub repo: &'a str,
    pub id: u64,
    pub status: &'a str,
    pub conclusion: Option<&'a str>,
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

#[derive(Debug, Clone, Deserialize)]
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
                .context("list installation repositories")?;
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
            .context("create installation client")?;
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
            .context("create installation token")?;
        tokens.insert(installation_id, (token.token.clone(), Instant::now()));
        Ok(token.token)
    }

    pub async fn repo(&self, installation_id: u64, owner: &str, repo: &str) -> Result<Repository> {
        let client = self.client(installation_id).await?;
        Ok(client
            .get(format!("/repos/{owner}/{repo}"), None::<&()>)
            .await?)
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
        Ok(client
            .get(
                format!("/repos/{owner}/{repo}/contents/{path}"),
                Some(&params),
            )
            .await?)
    }

    pub async fn pull(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        number: u64,
    ) -> Result<PullRequest> {
        let client = self.client(installation_id).await?;
        Ok(client
            .get(format!("/repos/{owner}/{repo}/pulls/{number}"), None::<&()>)
            .await?)
    }

    pub async fn open_pulls(
        &self,
        installation_id: u64,
        owner: &str,
        repo: &str,
        base: &str,
    ) -> Result<Vec<PullRequest>> {
        let client = self.client(installation_id).await?;
        let mut pulls = Vec::new();
        let mut page = 1u32;
        loop {
            let mut params = HashMap::new();
            params.insert("state", "open".to_owned());
            params.insert("base", base.to_owned());
            params.insert("per_page", "100".to_owned());
            params.insert("page", page.to_string());
            let batch: Vec<PullRequest> = client
                .get(format!("/repos/{owner}/{repo}/pulls"), Some(&params))
                .await?;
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
            .await?;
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
    ) -> Result<Option<u64>> {
        let client = self.client(installation_id).await?;
        let body = serde_json::json!({ "ref": reference });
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
            Err(err) => Err(err.into()),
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
        Ok(client
            .get(
                format!("/repos/{owner}/{repo}/actions/runs/{run_id}"),
                None::<&()>,
            )
            .await?)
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
            .await?;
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
        let mut params = HashMap::new();
        params.insert("per_page", "100".to_owned());
        let checks: CheckRuns = client
            .get(
                format!("/repos/{owner}/{repo}/commits/{sha}/check-runs"),
                Some(&params),
            )
            .await?;
        Ok(checks.check_runs)
    }

    pub async fn create_check_run(
        &self,
        installation_id: u64,
        run: &CheckRunSpec<'_>,
    ) -> Result<u64> {
        let client = self.client(installation_id).await?;
        let body = serde_json::json!({
            "name": run.name,
            "head_sha": run.head_sha,
            "status": "in_progress",
            "output": { "title": run.title, "summary": run.summary },
        });
        let created: CreatedCheckRun = client
            .post(
                format!("/repos/{}/{}/check-runs", run.owner, run.repo),
                Some(&body),
            )
            .await?;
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
            "output": { "title": run.title, "summary": run.summary },
        });
        if let Some(conclusion) = run.conclusion {
            body["conclusion"] = serde_json::Value::String(conclusion.to_owned());
        }
        let _: serde_json::Value = client
            .patch(
                format!("/repos/{}/{}/check-runs/{}", run.owner, run.repo, run.id),
                Some(&body),
            )
            .await?;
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
                    _ => Ok(MergeOutcome::Rejected {
                        status,
                        message: source.message.clone(),
                    }),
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
        let payload = serde_json::json!({ "body": body });
        let comment: Comment = client
            .post(
                format!("/repos/{owner}/{repo}/issues/{number}/comments"),
                Some(&payload),
            )
            .await?;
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
        bail!("delete comment failed: {status}");
    }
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
    fn decodes_base64_content() {
        let content = Content {
            content: "aGVsbG8K".into(),
            encoding: "base64".into(),
            sha: "x".into(),
        };
        assert_eq!(decode_content(&content).unwrap(), "hello\n");
    }
}
