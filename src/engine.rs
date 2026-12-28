use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::sync::{Mutex, Notify, RwLock};
use tracing::{debug, error, info, warn};

use crate::commands::{self, Command, Parsed};
use crate::config::{
    CONFIG_PATH, DispatchContext, DispatchNeeds, InvalidConfig, RepoConfig, Role, WorkflowConfig,
    invalid_config,
};
use crate::git::{Git, RebaseOutcome};
use crate::github::{
    CheckRun, CheckRunSpec, CheckRunUpdate, Github, MergeOutcome, PullRequest, decode_content,
};
use crate::github::{
    error_chain, error_rate_limit_reset, error_status, is_rate_limited, redact_secrets,
};
use crate::policy::PrSnapshot;
use crate::storage::{
    ConfigNoticeRecord, DependencyRecord, HeadRecord, MirrorRecord, PrRecord, RepoRecord, State,
    Storage, WatchRecord,
};

pub const TICK: Duration = Duration::from_secs(45);

/// Re-list installations after a successful discovery. Installation webhooks
/// are the primary signal; this is the fallback for a missed delivery.
const DISCOVERY_REFRESH: Duration = Duration::from_secs(60 * 60);
/// Retry a failed discovery on the tick with a modest backoff. Repeating the
/// full listing every 45 s is what exhausts the installation rate limit.
const DISCOVERY_RETRY: Duration = Duration::from_secs(5 * 60);
/// GitHub reports a reset in whole seconds; wait a little past it.
const RATE_LIMIT_MARGIN: Duration = Duration::from_secs(10);
/// Cooldown when GitHub throttles without an `x-ratelimit-reset` header.
const RATE_LIMIT_FALLBACK: Duration = Duration::from_secs(60);
/// Refresh a cached repository config at least this often. A default-branch
/// push invalidates it immediately; the TTL only covers a missed webhook.
const CONFIG_REFRESH: Duration = Duration::from_secs(5 * 60);

/// The required check run the App publishes on the tested head.
pub const CHECK_NAME: &str = "anastome";

const LABEL_QUEUE: &str = "queue";
const LABEL_CHECKS: &str = "checks";
const LABEL_FAILED: &str = "failed";
const LABEL_MERGED: &str = "merged";
const LABEL_SUFFIXES: [&str; 4] = [LABEL_QUEUE, LABEL_CHECKS, LABEL_FAILED, LABEL_MERGED];

#[derive(Debug, Clone)]
pub struct RepoSpec {
    pub repo_id: u64,
    pub owner: String,
    pub name: String,
    pub installation_id: u64,
    pub default_branch: String,
}

impl RepoSpec {
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// A managed repository whose configuration could not be used, together with
/// the error to show the user.
pub struct ConfigProblem {
    pub spec: RepoSpec,
    pub error: anyhow::Error,
}

impl AppState {
    /// The App's slug, as it appears in check run `app.slug`.
    fn app_slug(&self) -> &str {
        self.bot_login
            .strip_suffix("[bot]")
            .unwrap_or(&self.bot_login)
    }
}

/// Discovery and GitHub rate-limit state. Both are process-wide: the service
/// manages one App, and installation tokens normally share a limit.
#[derive(Debug, Default)]
pub struct Discovery {
    /// Do not run another discovery before this instant.
    retry_at: Option<Instant>,
    /// GitHub explicitly throttled us until this instant.
    rate_limited_until: Option<Instant>,
}

impl Discovery {
    fn due(&self, now: Instant) -> bool {
        self.retry_at.is_none_or(|at| now >= at)
    }

    fn schedule(&mut self, delay: Duration) {
        self.retry_at = Some(Instant::now() + delay);
    }

    fn schedule_reset(&mut self, reset: Option<u64>) {
        let until = reset
            .and_then(epoch_instant)
            .map(|at| at + RATE_LIMIT_MARGIN)
            .unwrap_or_else(|| Instant::now() + RATE_LIMIT_FALLBACK);
        self.rate_limited_until = Some(until);
        self.retry_at = Some(until);
    }
}

fn epoch_instant(epoch: u64) -> Option<Instant> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Instant::now() + Duration::from_secs(epoch.saturating_sub(now)))
}

/// Parsed `.github/anastome.yml`, cached until a default-branch push or the
/// safety TTL says to read it again.
#[derive(Debug, Clone)]
pub struct CachedConfig {
    pub config: RepoConfig,
    fetched_at: Instant,
}

impl CachedConfig {
    fn fresh(&self, now: Instant) -> bool {
        now.duration_since(self.fetched_at) < CONFIG_REFRESH
    }
}

/// Coalesces webhook-driven reconciles into one worker.
///
/// A CI run emits a burst of `check_run`, `workflow_run`, and `push` events.
/// Running a full reconcile per event duplicates work and multiplies API
/// calls. Requests only set a dirty bit; the worker runs one pass per burst and
/// another only if events arrived while it was already working.
#[derive(Debug, Default)]
pub struct ReconcileRequest {
    dirty: AtomicBool,
    notify: Notify,
}

impl ReconcileRequest {
    pub fn request(&self) {
        self.dirty.store(true, Ordering::SeqCst);
        self.notify.notify_one();
    }

    fn take(&self) -> bool {
        self.dirty.swap(false, Ordering::SeqCst)
    }

    async fn wait(&self) {
        self.notify.notified().await;
    }
}

pub struct AppState {
    pub storage: Arc<Storage>,
    pub git: Arc<Git>,
    pub github: Arc<Github>,
    pub webhook_secret: Arc<Vec<u8>>,
    pub bot_login: String,
    pub repos: RwLock<Vec<RepoSpec>>,
    pub configs: RwLock<HashMap<u64, CachedConfig>>,
    /// Configs loaded from a PR head, keyed by `(repo_id, commit SHA)`. Only
    /// used when the default-branch config is missing or invalid.
    pub pr_configs: RwLock<HashMap<(u64, String), CachedConfig>>,
    pub reconcile: ReconcileRequest,
    /// Repositories whose managed labels have already been created.
    pub labels_ready: Mutex<HashSet<(u64, String)>>,
    pub discovery: Mutex<Discovery>,
    /// Serialises configuration-error comments so two webhook deliveries for
    /// the same PR cannot post duplicates.
    pub config_notices: Mutex<()>,
    pub lock: Mutex<()>,
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

async fn bootstrap_spec(state: &Arc<AppState>, spec: &RepoSpec) -> Result<()> {
    fetch_config(state, spec).await?;
    info!(
        repo = %spec.full_name(),
        installation = spec.installation_id,
        "repository bootstrapped"
    );
    Ok(())
}

struct LoadedConfig {
    config: RepoConfig,
    sha: String,
    yaml: String,
}

/// Read `.github/anastome.yml` from an arbitrary revision. Callers decide
/// whether the result becomes the repository config or a PR-only fallback.
async fn load_config(state: &AppState, spec: &RepoSpec, reference: &str) -> Result<LoadedConfig> {
    let content = state
        .github
        .file(
            spec.installation_id,
            &spec.owner,
            &spec.name,
            CONFIG_PATH,
            reference,
        )
        .await
        .with_context(|| format!("fetch {CONFIG_PATH} from {}@{reference}", spec.full_name()))?;
    let yaml = decode_content(&content).map_err(|err| {
        anyhow::Error::new(InvalidConfig::new(format!(
            "decode {CONFIG_PATH} from {}@{reference}: {err:#}",
            spec.full_name()
        )))
    })?;
    let config = RepoConfig::parse(&yaml)
        .with_context(|| format!("parse {CONFIG_PATH} of {}@{reference}", spec.full_name()))?;
    for warning in config.warnings() {
        warn!(repo = %spec.full_name(), reference, "{warning}");
    }
    Ok(LoadedConfig {
        config,
        sha: content.sha,
        yaml,
    })
}

/// Read the default-branch config, persist the raw YAML in `REPOS`, and
/// refresh the in-memory cache. This always hits GitHub; [`config_for`]
/// decides whether the cache is still good.
async fn fetch_config(state: &AppState, spec: &RepoSpec) -> Result<RepoConfig> {
    let loaded = load_config(state, spec, &spec.default_branch).await?;

    // Keep `activated_at` across a refresh; only a newly discovered identity
    // starts a fresh record.
    let activated_at = state
        .storage
        .get_repo(spec.repo_id)
        .context("read repo record")?
        .map_or_else(now, |record| record.activated_at);
    state
        .storage
        .put_repo(
            spec.repo_id,
            &RepoRecord {
                installation_id: spec.installation_id,
                owner: spec.owner.clone(),
                name: spec.name.clone(),
                default_branch: spec.default_branch.clone(),
                activated_at,
                config_sha: Some(loaded.sha),
                config_yaml: Some(loaded.yaml),
                updated_at: now(),
            },
        )
        .context("persist repo config")?;
    state.configs.write().await.insert(
        spec.repo_id,
        CachedConfig {
            config: loaded.config.clone(),
            fetched_at: Instant::now(),
        },
    );
    debug!(repo = %spec.full_name(), "repository config refreshed");
    Ok(loaded.config)
}

/// The config at one PR head. It is keyed by commit SHA because the same
/// commit always contains the same file, and a force-push gets a new key.
async fn config_for_commit(
    state: &AppState,
    spec: &RepoSpec,
    reference: &str,
) -> Result<RepoConfig> {
    let key = (spec.repo_id, reference.to_owned());
    let now = Instant::now();
    {
        let cache = state.pr_configs.read().await;
        if let Some(cached) = cache.get(&key)
            && cached.fresh(now)
        {
            return Ok(cached.config.clone());
        }
    }
    let loaded = load_config(state, spec, reference).await?;
    let config = loaded.config;
    let mut cache = state.pr_configs.write().await;
    // The fallback is only active while the default-branch config is broken,
    // so keep this cache small: entries only need to outlive a reconcile burst.
    cache.retain(|_, cached| now.duration_since(cached.fetched_at) < CONFIG_REFRESH);
    cache.insert(
        key,
        CachedConfig {
            config: config.clone(),
            fetched_at: now,
        },
    );
    Ok(config)
}

/// Whether a failure loading the default-branch config should make anastome
/// try the PR head instead: the file is absent or exists but is unusable.
fn config_fallback_eligible(err: &anyhow::Error) -> bool {
    invalid_config(err).is_some() || error_status(err) == Some(404)
}

/// Resolve the config for one PR. Normally this is the default-branch config.
/// When that is missing or invalid, use the config at the PR head so a PR can
/// migrate the schema before it lands on the default branch.
async fn config_for_pr(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    number: u64,
    head_sha: Option<&str>,
) -> Result<RepoConfig> {
    match config_for(state, spec).await {
        Ok(config) => Ok(config),
        Err(base_err) if config_fallback_eligible(&base_err) => {
            let sha = match head_sha {
                Some(sha) => sha.to_owned(),
                None => {
                    state
                        .github
                        .pull(spec.installation_id, &spec.owner, &spec.name, number)
                        .await
                        .with_context(|| format!("resolve PR #{number} head config"))?
                        .head
                        .sha
                }
            };
            match config_for_commit(state, spec, &sha).await {
                Ok(config) => Ok(config),
                // A broken file on the PR head is what the author needs to fix.
                Err(head_err) if invalid_config(&head_err).is_some() => Err(head_err),
                // The PR head has no config either. Report the original
                // default-branch failure, which is the actionable one.
                Err(_) => Err(base_err),
            }
        }
        Err(err) => Err(err),
    }
}

/// Resolve any configured repository that is not in the current spec list.
/// A deleted and recreated repository, or a changed installation, is adopted
/// from the webhook; this covers a repository that was absent at startup.
/// Discover repositories from the App installations. Installing the App is the
/// grant; a valid `.github/anastome.yml` is the per-repo opt-in.
///
/// This lists every installation and every repository, so it is deliberately
/// not part of the 45 s reconcile: doing that on each webhook drains the
/// installation's API quota. It runs at startup, on installation webhooks,
/// and as an hourly fallback.
pub async fn discover_repos(state: &Arc<AppState>) {
    let mut discovery = state.discovery.lock().await;
    discover(state, &mut discovery).await;
}

/// Run discovery only when the previous pass is old enough, or when GitHub's
/// rate limit has reset. Called by the periodic tick.
pub async fn maybe_discover_repos(state: &Arc<AppState>) {
    // If another task is already discovering, let it finish; the tick will
    // pick up the result and this event can reconcile from the current state.
    let Ok(mut discovery) = state.discovery.try_lock() else {
        return;
    };
    if !discovery.due(Instant::now()) {
        return;
    }
    discover(state, &mut discovery).await;
}

async fn discover(state: &Arc<AppState>, discovery: &mut Discovery) {
    let installations = match state.github.installations().await {
        Ok(installations) => installations,
        Err(err) => {
            warn!(
                app_id = state.github.app_id(),
                error = %error_chain(&err),
                "cannot list App installations"
            );
            schedule_failure(discovery, &err);
            return;
        }
    };

    let mut installed = Vec::new();
    let mut complete = true;
    let mut throttled = false;
    let mut reset = None;
    for installation in installations {
        match state
            .github
            .installation_repositories(installation.id)
            .await
        {
            Ok(repos) => {
                for repo in repos {
                    let Some((owner, name)) = repo.full_name.split_once('/') else {
                        continue;
                    };
                    installed.push(RepoSpec {
                        repo_id: repo.id,
                        owner: owner.to_owned(),
                        name: name.to_owned(),
                        installation_id: installation.id,
                        default_branch: repo.default_branch,
                    });
                }
            }
            Err(err) => {
                complete = false;
                warn!(
                    installation = installation.id,
                    error = %error_chain(&err),
                    "cannot list installation repositories"
                );
                if is_rate_limited(&err) {
                    throttled = true;
                    reset = reset.max(error_rate_limit_reset(&err));
                }
            }
        }
    }

    for spec in &installed {
        let known = {
            let repos = state.repos.read().await;
            repos.iter().any(|repo| repo.repo_id == spec.repo_id)
        };
        if known {
            continue;
        }
        match bootstrap_spec(state, spec).await {
            Ok(()) => {
                let mut repos = state.repos.write().await;
                if !repos.iter().any(|repo| repo.repo_id == spec.repo_id) {
                    repos.push(spec.clone());
                }
                info!(
                    repo = %spec.full_name(),
                    installation = spec.installation_id,
                    "repository discovered"
                );
            }
            Err(err) if invalid_config(&err).is_some() => {
                // The repository opted in with a file that this version cannot
                // read. Keep it managed so reconcile can use the config at each
                // PR head; a migration PR can run before the file lands on the
                // default branch.
                let mut repos = state.repos.write().await;
                if !repos.iter().any(|repo| repo.repo_id == spec.repo_id) {
                    repos.push(spec.clone());
                }
                warn!(
                    repo = %spec.full_name(),
                    installation = spec.installation_id,
                    error = %error_chain(&err),
                    "repository discovered with invalid default config; using pull request configs"
                );
            }
            Err(err) => {
                log_bootstrap_failure(spec, &err, "no usable config; not managing");
                if is_rate_limited(&err) {
                    throttled = true;
                    reset = reset.max(error_rate_limit_reset(&err));
                }
            }
        }
    }

    if complete {
        let ids: HashSet<u64> = installed.iter().map(|spec| spec.repo_id).collect();
        {
            let mut repos = state.repos.write().await;
            let before = repos.len();
            repos.retain(|spec| ids.contains(&spec.repo_id));
            if repos.len() != before {
                info!("removed repositories that are no longer installed");
            }
        }
        state
            .configs
            .write()
            .await
            .retain(|repo_id, _| ids.contains(repo_id));
    }

    if throttled {
        discovery.schedule_reset(reset);
    } else if complete {
        discovery.schedule(DISCOVERY_REFRESH);
    } else {
        discovery.schedule(DISCOVERY_RETRY);
    }
}

/// A failure without a parsed rate-limit reset still backs off, instead of
/// retrying on every tick.
fn schedule_failure(discovery: &mut Discovery, err: &anyhow::Error) {
    if is_rate_limited(err) {
        discovery.schedule_reset(error_rate_limit_reset(err));
    } else {
        discovery.schedule(DISCOVERY_RETRY);
    }
}

/// Adopt the repository identity from a webhook. This makes a recreated repo
/// or a reinstalled App work without restarting the process. Storage is keyed
/// by repo id, so a recreation starts a fresh record; the old one is orphaned.
///
/// Returns the failure when this webhook tried to bootstrap a repository and
/// its configuration could not be loaded, so the caller can tell the PR author
/// instead of silently ignoring them.
pub async fn adopt_webhook_repo(state: &Arc<AppState>, payload: &Value) -> Option<ConfigProblem> {
    let full_name = payload
        .pointer("/repository/full_name")
        .and_then(Value::as_str)?;
    let repo_id = payload.pointer("/repository/id").and_then(Value::as_u64)?;
    let installation_id = payload.pointer("/installation/id").and_then(Value::as_u64);
    let default_branch = payload
        .pointer("/repository/default_branch")
        .and_then(Value::as_str);
    let owner = payload
        .pointer("/repository/owner/login")
        .and_then(Value::as_str);
    let name = payload.pointer("/repository/name").and_then(Value::as_str);

    let existing = {
        let repos = state.repos.read().await;
        repos
            .iter()
            .find(|spec| spec.full_name().eq_ignore_ascii_case(full_name))
            .cloned()
    };

    if let Some(mut spec) = existing {
        let installation_id = installation_id.unwrap_or(spec.installation_id);
        let default_branch = default_branch.unwrap_or(&spec.default_branch).to_owned();
        if spec.repo_id == repo_id
            && spec.installation_id == installation_id
            && spec.default_branch == default_branch
        {
            return None;
        }
        warn!(
            repo = %full_name,
            old_repo = spec.repo_id,
            new_repo = repo_id,
            old_installation = spec.installation_id,
            new_installation = installation_id,
            "repository identity changed; adopting"
        );
        spec.repo_id = repo_id;
        spec.installation_id = installation_id;
        spec.default_branch = default_branch;
        {
            let mut repos = state.repos.write().await;
            if let Some(current) = repos
                .iter_mut()
                .find(|current| current.full_name().eq_ignore_ascii_case(full_name))
            {
                *current = spec.clone();
            }
        }
        if let Some(problem) = bootstrap_webhook_spec(state, &spec, payload).await {
            return Some(problem);
        }
        return None;
    }

    let (Some(owner), Some(name), Some(installation_id)) = (owner, name, installation_id) else {
        return None;
    };
    let spec = RepoSpec {
        repo_id,
        owner: owner.to_owned(),
        name: name.to_owned(),
        installation_id,
        default_branch: default_branch.unwrap_or("main").to_owned(),
    };
    match bootstrap_webhook_spec(state, &spec, payload).await {
        None => {
            let mut repos = state.repos.write().await;
            if !repos.iter().any(|repo| repo.repo_id == spec.repo_id) {
                repos.push(spec.clone());
            }
            info!(
                repo = %spec.full_name(),
                installation = spec.installation_id,
                "repository discovered from webhook"
            );
            None
        }
        Some(problem) => Some(problem),
    }
}

/// Bootstrap from the default branch. If that config is missing or invalid,
/// try the config at this PR's head instead, so a PR that migrates the schema
/// can run before the new file lands on the default branch.
async fn bootstrap_webhook_spec(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    payload: &Value,
) -> Option<ConfigProblem> {
    let base_err = match bootstrap_spec(state, spec).await {
        Ok(()) => return None,
        Err(err) => err,
    };
    if config_fallback_eligible(&base_err)
        && let Some(reference) = payload_config_revision(state, spec, payload).await
    {
        match config_for_commit(state, spec, &reference).await {
            Ok(_) => {
                info!(
                    repo = %spec.full_name(),
                    reference,
                    "repository bootstrapped from pull request config"
                );
                return None;
            }
            Err(head_err) if invalid_config(&head_err).is_some() => {
                log_bootstrap_failure(spec, &head_err, "no usable pull request config");
                return Some(ConfigProblem {
                    spec: spec.clone(),
                    error: head_err,
                });
            }
            Err(_) => {}
        }
    }
    log_bootstrap_failure(spec, &base_err, "no usable config; not managing");
    Some(ConfigProblem {
        spec: spec.clone(),
        error: base_err,
    })
}

/// The commit whose `.github/anastome.yml` represents this PR. A pull_request
/// payload carries it directly; otherwise resolve the PR number.
async fn payload_config_revision(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    payload: &Value,
) -> Option<String> {
    for path in [
        "/pull_request/head/sha",
        "/check_run/head_sha",
        "/check_suite/head_sha",
        "/workflow_run/head_sha",
    ] {
        if let Some(sha) = payload.pointer(path).and_then(Value::as_str) {
            return Some(sha.to_owned());
        }
    }
    let number = *payload_pull_requests(payload).first()?;
    state
        .github
        .pull(spec.installation_id, &spec.owner, &spec.name, number)
        .await
        .ok()
        .map(|pull| pull.head.sha)
}

/// A missing `.github/anastome.yml` is an opt-out, but an existing file that
/// does not parse or validate is a user error and deserves a warning.
fn log_bootstrap_failure(spec: &RepoSpec, err: &anyhow::Error, message: &str) {
    if invalid_config(err).is_some() {
        warn!(
            repo = %spec.full_name(),
            error = %error_chain(err),
            "repository configuration is invalid; not managing"
        );
    } else {
        debug!(
            repo = %spec.full_name(),
            error = %error_chain(err),
            "{message}"
        );
    }
}

/// Tell the PR why the repository's configuration was rejected. The exact
/// error is included, because "the bot is silent" is impossible to debug from
/// the PR alone.
pub async fn report_config_problem(state: &Arc<AppState>, payload: &Value, problem: ConfigProblem) {
    if invalid_config(&problem.error).is_none() {
        return;
    }
    if payload.pointer("/sender/login").and_then(Value::as_str) == Some(state.bot_login.as_str()) {
        return;
    }
    let numbers = payload_pull_requests(payload);
    if numbers.is_empty() {
        return;
    }
    let detail = error_chain(&problem.error);
    let body = config_error_body(&detail);

    // Serialise the whole check/post/store sequence: check_run and
    // workflow_run deliveries for the same PR often arrive concurrently.
    let _guard = state.config_notices.lock().await;
    for number in numbers {
        post_config_notice(state, &problem.spec, number, &detail, &body).await;
    }
}

async fn report_config_problem_on(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    number: u64,
    err: &anyhow::Error,
) {
    if invalid_config(err).is_none() {
        return;
    }
    let detail = error_chain(err);
    let body = config_error_body(&detail);
    let _guard = state.config_notices.lock().await;
    post_config_notice(state, spec, number, &detail, &body).await;
}

async fn post_config_notice(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    number: u64,
    detail: &str,
    body: &str,
) {
    let previous = match state.storage.config_notice(spec.repo_id, number) {
        Ok(previous) => previous,
        Err(err) => {
            warn!(
                repo = %spec.full_name(),
                pr = number,
                error = %error_chain(&err),
                "cannot read config notice"
            );
            return;
        }
    };
    if previous
        .as_ref()
        .is_some_and(|notice| notice.error == detail)
    {
        return;
    }

    match state
        .github
        .comment(spec.installation_id, &spec.owner, &spec.name, number, body)
        .await
    {
        Ok(id) => {
            // A different error on the same PR replaces the old comment
            // rather than leaving two contradictory explanations.
            if let Some(comment_id) = previous.and_then(|notice| notice.comment_id)
                && let Err(err) = state
                    .github
                    .delete_comment(spec.installation_id, &spec.owner, &spec.name, comment_id)
                    .await
            {
                warn!(
                    repo = %spec.full_name(),
                    pr = number,
                    comment = comment_id,
                    error = %error_chain(&err),
                    "cannot delete stale config notice"
                );
            }
            if let Err(err) = state.storage.put_config_notice(
                spec.repo_id,
                number,
                &ConfigNoticeRecord {
                    error: detail.to_owned(),
                    comment_id: Some(id),
                    updated_at: now(),
                },
            ) {
                warn!(
                    repo = %spec.full_name(),
                    pr = number,
                    error = %error_chain(&err),
                    "cannot record config notice"
                );
            }
            info!(
                repo = %spec.full_name(),
                pr = number,
                "posted repository configuration error"
            );
        }
        Err(err) => {
            warn!(
                repo = %spec.full_name(),
                pr = number,
                error = %error_chain(&err),
                "cannot post repository configuration error"
            );
        }
    }
}

/// Re-read the effective config for a repository that is already managed. This
/// catches a config that became invalid after startup (for example a push to
/// the default branch), where adoption returns early without fetching.
pub async fn report_managed_config_problem(state: &Arc<AppState>, payload: &Value) {
    // Only direct PR events. check_run/workflow_run bursts share one reconcile
    // and must not each trigger a config fetch when the cached copy is invalid.
    if payload.get("pull_request").is_none() && payload.pointer("/issue/pull_request").is_none() {
        return;
    }
    if payload.pointer("/sender/login").and_then(Value::as_str) == Some(state.bot_login.as_str()) {
        return;
    }
    let Some(repo_id) = payload.pointer("/repository/id").and_then(Value::as_u64) else {
        return;
    };
    let spec = {
        let repos = state.repos.read().await;
        repos.iter().find(|spec| spec.repo_id == repo_id).cloned()
    };
    let Some(spec) = spec else {
        return;
    };
    let head_sha = payload
        .pointer("/pull_request/head/sha")
        .and_then(Value::as_str);
    for number in payload_pull_requests(payload) {
        match config_for_pr(state, &spec, number, head_sha).await {
            Ok(_) => {}
            Err(err) if invalid_config(&err).is_some() => {
                report_config_problem_on(state, &spec, number, &err).await;
            }
            Err(_) => {}
        }
    }
}

/// PR numbers a webhook payload refers to. Check and workflow events carry the
/// PRs they ran for; pull_request and issue_comment carry the PR directly.
fn payload_pull_requests(payload: &Value) -> Vec<u64> {
    let mut numbers = Vec::new();
    if let Some(number) = payload
        .pointer("/pull_request/number")
        .and_then(Value::as_u64)
    {
        numbers.push(number);
    }
    if payload.pointer("/issue/pull_request").is_some()
        && let Some(number) = payload.pointer("/issue/number").and_then(Value::as_u64)
    {
        numbers.push(number);
    }
    for path in [
        "/check_run/pull_requests",
        "/check_suite/pull_requests",
        "/workflow_run/pull_requests",
    ] {
        if let Some(items) = payload.pointer(path).and_then(Value::as_array) {
            for item in items {
                if let Some(number) = item.get("number").and_then(Value::as_u64) {
                    numbers.push(number);
                }
            }
        }
    }
    numbers.sort_unstable();
    numbers.dedup();
    numbers
}

fn config_error_body(detail: &str) -> String {
    format!(
        "anastome: cannot use `.github/anastome.yml`, so this pull request is not being managed.\n\n\
         ```text\n{detail}\n```\n\n\
         Fix the file on the default branch or on this pull request's branch and push. \
         anastome reloads it automatically. See `examples/config.example.yml` in the anastome repository for the expected format."
    )
}

/// The repository config, from the in-memory cache when it is still fresh.
///
/// A default-branch push invalidates it (see [`handle_push`]); `CONFIG_REFRESH`
/// is the fallback for a missed delivery. Config changes are rare, so this
/// removes one GitHub API call per repository from every reconcile.
pub async fn config_for(state: &AppState, spec: &RepoSpec) -> Result<RepoConfig> {
    let cached = {
        let configs = state.configs.read().await;
        configs.get(&spec.repo_id).cloned()
    };
    if let Some(cached) = cached
        && cached.fresh(Instant::now())
    {
        return Ok(cached.config);
    }
    fetch_config(state, spec).await
}

/// Drop the cached config when the default branch moves. `config_for` reads
/// `.github/anastome.yml` from that branch, so a push can change the base,
/// dispatched workflows, or required checks. The reconcile triggered by the
/// same webhook reads the new file.
pub async fn handle_push(state: &AppState, payload: &Value) {
    let Some(repo_id) = payload.pointer("/repository/id").and_then(Value::as_u64) else {
        return;
    };
    let Some(reference) = payload.get("ref").and_then(Value::as_str) else {
        return;
    };
    let default_branch = {
        let repos = state.repos.read().await;
        repos
            .iter()
            .find(|spec| spec.repo_id == repo_id)
            .map(|spec| spec.default_branch.clone())
    };
    let Some(default_branch) = default_branch else {
        return;
    };
    if reference.strip_prefix("refs/heads/") != Some(default_branch.as_str()) {
        return;
    }
    if state.configs.write().await.remove(&repo_id).is_some() {
        debug!(
            repo_id,
            branch = %default_branch,
            "repository config cache invalidated"
        );
    }
}

/// The single owner of webhook- and tick-triggered reconciles.
pub async fn run_reconciler(state: Arc<AppState>) {
    loop {
        state.reconcile.wait().await;
        while state.reconcile.take() {
            reconcile_all(state.clone()).await;
        }
    }
}

pub async fn reconcile_all(state: Arc<AppState>) {
    if let Some(until) = state.discovery.lock().await.rate_limited_until
        && Instant::now() < until
    {
        debug!("GitHub rate limit active; skipping reconcile");
        return;
    }

    let _guard = state.lock.lock().await;
    let specs = state.repos.read().await.clone();
    for spec in &specs {
        if let Err(err) = reconcile_repo(&state, spec).await {
            warn!(
                repo = %spec.full_name(),
                installation = spec.installation_id,
                error = %error_chain(&err),
                "reconcile failed"
            );
            if note_rate_limit(&state, &err).await {
                // The remaining repositories share the installation quota.
                // Retrying now only produces more rejections.
                break;
            }
        }
    }
}

/// Record an explicit GitHub throttle so the next ticks skip API calls until
/// the reset, instead of logging the same rejection every 45 s.
async fn note_rate_limit(state: &AppState, err: &anyhow::Error) -> bool {
    if !is_rate_limited(err) {
        return false;
    }
    let mut discovery = state.discovery.lock().await;
    discovery.schedule_reset(error_rate_limit_reset(err));
    true
}

async fn reconcile_repo(state: &Arc<AppState>, spec: &RepoSpec) -> Result<()> {
    let base_config = match config_for(state, spec).await {
        Ok(config) => Some(config),
        Err(err) if config_fallback_eligible(&err) => {
            warn!(
                repo = %spec.full_name(),
                error = %error_chain(&err),
                "default-branch config unavailable; using pull request head configs"
            );
            None
        }
        Err(err) => return Err(err),
    };
    let token = state.github.token(spec.installation_id).await?;
    let mirror = state
        .git
        .ensure_mirror(&spec.owner, &spec.name, &token)
        .await
        .with_context(|| format!("prepare mirror for {}", spec.full_name()))?;
    state
        .git
        .fetch(&mirror, &token)
        .await
        .with_context(|| format!("fetch {}", spec.full_name()))?;
    let base = base_config.as_ref().map(|config| config.base.as_str());
    let mut pulls = state
        .github
        .open_pulls(spec.installation_id, &spec.owner, &spec.name, base)
        .await?;

    // The list-pulls endpoint omits `maintainer_can_modify`. Re-read fork PRs
    // individually so reconciliation sees the author's edit consent instead of
    // treating it as false and dequeueing the PR.
    for pull in &mut pulls {
        if pull_is_fork(spec, pull) {
            match state
                .github
                .pull(spec.installation_id, &spec.owner, &spec.name, pull.number)
                .await
            {
                Ok(full) => *pull = full,
                Err(err) => warn!(
                    repo = %spec.full_name(),
                    pr = pull.number,
                    error = %error_chain(&err),
                    "cannot read fork pull request details"
                ),
            }
        }
    }

    // A fork PR's commits are not on a branch in the base repository. Fetch
    // them from the base repository's `refs/pull/<n>/head`, which works
    // without access to the fork.
    for pull in &pulls {
        if pull_is_fork(spec, pull)
            && let Err(err) = ensure_fork_head_fetched(state, spec, &mirror, &token, pull).await
        {
            warn!(
                repo = %spec.full_name(),
                pr = pull.number,
                head_repo = ?pull.head.repo.as_ref().map(|repo| &repo.full_name),
                error = %error_chain(&err),
                "cannot fetch fork pull request head"
            );
        }
    }

    for pull in &pulls {
        let config = match &base_config {
            Some(config) => config.clone(),
            None => match config_for_commit(state, spec, &pull.head.sha).await {
                Ok(config) => config,
                Err(err) if invalid_config(&err).is_some() => {
                    report_config_problem_on(state, spec, pull.number, &err).await;
                    continue;
                }
                Err(err) if error_status(&err) == Some(404) => {
                    debug!(
                        repo = %spec.full_name(),
                        pr = pull.number,
                        "pull request head has no config; skipping in fallback mode"
                    );
                    continue;
                }
                Err(err) => {
                    warn!(
                        repo = %spec.full_name(),
                        pr = pull.number,
                        error = %error_chain(&err),
                        "cannot load pull request head config"
                    );
                    continue;
                }
            },
        };
        // In fallback mode the payload contains PRs for every base; only take
        // the ones whose own head config says they belong to this base.
        if pull.base.r#ref.as_deref() != Some(config.base.as_str()) {
            continue;
        }
        let base_oid = match state.git.remote_tip(&mirror, &config.base).await {
            Ok(oid) => oid,
            Err(err) => {
                warn!(
                    repo = %spec.full_name(),
                    base = %config.base,
                    error = %error_chain(&err),
                    "cannot resolve base for pull request"
                );
                continue;
            }
        };
        if let Err(err) =
            reconcile_pull(state, spec, &config, &mirror, &base_oid, &token, pull).await
        {
            warn!(
                repo = %spec.full_name(),
                installation = spec.installation_id,
                pr = pull.number,
                error = %error_chain(&err),
                "PR reconcile failed"
            );
        }
    }

    if let Some(config) = &base_config {
        sync_terminal_mirrors(state, spec, config).await;
    }

    // A user run can outlive its PR. Report it instead of leaving the watch and
    // the transient "dispatched CI" comment behind.
    let open: HashSet<u64> = pulls.iter().map(|pull| pull.number).collect();
    for (number, watch) in state.storage.list_watches(spec.repo_id)? {
        if open.contains(&number) {
            continue;
        }
        let still_open = state
            .github
            .pull(spec.installation_id, &spec.owner, &spec.name, number)
            .await
            .is_ok_and(|pull| pull.state.eq_ignore_ascii_case("open"));
        if still_open {
            continue;
        }
        let config = match &base_config {
            Some(config) => config.clone(),
            None => match config_for_commit(state, spec, &watch.head_sha).await {
                Ok(config) => config,
                Err(err) => {
                    warn!(
                        repo = %spec.full_name(),
                        pr = number,
                        error = %error_chain(&err),
                        "cannot load config for user run"
                    );
                    continue;
                }
            },
        };
        if let Err(err) = report_user_run(state, spec, &config, number, true).await {
            warn!(repo = %spec.full_name(), pr = number, error = %error_chain(&err), "cannot close user-run watch");
        }
    }

    // Recovery: never let a stale ACTIVE record block the queue.
    let active = match &base_config {
        Some(config) => state
            .storage
            .active(spec.repo_id, &config.base)?
            .map(|number| vec![(config.base.clone(), number)])
            .unwrap_or_default(),
        None => state.storage.list_active(spec.repo_id)?,
    };
    for (base, number) in active {
        let stale = match state.storage.get_pr(spec.repo_id, number)? {
            Some(pr) => !pr.state()?.is_active(),
            None => true,
        };
        if stale {
            warn!(repo = %spec.full_name(), pr = number, %base, "clearing stale active attempt");
            state.storage.clear_active(spec.repo_id, &base)?;
        }
    }

    advance(state, spec, base_config.as_ref(), &mirror)
        .await
        .with_context(|| format!("advance {} queue", spec.full_name()))
}

async fn reconcile_pull(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    config: &RepoConfig,
    mirror: &std::path::Path,
    base_oid: &str,
    token: &str,
    pull: &PullRequest,
) -> Result<()> {
    let result = reconcile_pull_state(state, spec, config, mirror, base_oid, token, pull).await;
    // Labels are derived from the *persisted* state, so a partial failure above
    // still converges on the next tick. Sync after the state changes, using the
    // label list we already fetched with the PR.
    if config.labels.enabled
        && let Ok(Some(record)) = state.storage.get_pr(spec.repo_id, pull.number)
        && let Ok(pr_state) = record.state()
    {
        sync_labels(state, spec, config, pull.number, &pull.labels(), pr_state).await;
    }
    result
}

async fn reconcile_pull_state(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    config: &RepoConfig,
    mirror: &std::path::Path,
    base_oid: &str,
    token: &str,
    pull: &PullRequest,
) -> Result<()> {
    let now = now();
    report_user_run(state, spec, config, pull.number, false).await?;
    let snapshot = snapshot(pull);
    let existing = state.storage.get_pr(spec.repo_id, pull.number)?;
    state.storage.put_head(
        spec.repo_id,
        pull.number,
        &HeadRecord {
            repo_full_name: snapshot.head_repo_full_name.clone(),
            maintainer_can_modify: snapshot.maintainer_can_modify,
        },
    )?;

    // A fork PR is managed only when its author allowed maintainer edits;
    // otherwise track it as a candidate only. `workflow_dispatch` is handled
    // with a temporary branch in this repository when the PR is attempted.
    let same_repo = snapshot.head_repo_full_name.as_deref() == Some(&spec.full_name());
    let managed_head =
        same_repo || (snapshot.head_repo_full_name.is_some() && snapshot.maintainer_can_modify);
    // A dependent PR's diff can shrink when the PR it waits for lands, even
    // though its own head did not move. Do not reuse the cached patch-id in
    // that case; the base-relative diff is what CI will test.
    let has_dependency = state
        .storage
        .get_dependency(spec.repo_id, pull.number)?
        .is_some();
    let cached = existing
        .as_ref()
        .filter(|pr| !has_dependency && pr.head_sha == pull.head.sha && !pr.patch_id.is_empty())
        .map(|pr| pr.patch_id.clone());
    let patch = if let Some(patch) = cached {
        patch
    } else if managed_head && pull.state == "open" {
        // A push can land between the mirror fetch and listing open pulls.
        // Fetch the new head before computing its patch-id so the first
        // reconcile after a push does not fail on an unknown commit.
        if let Err(err) = ensure_head_commit(state, spec, mirror, token, pull).await {
            warn!(
                repo = %spec.full_name(),
                pr = pull.number,
                error = %error_chain(&err),
                "cannot fetch missing pull request head"
            );
        }
        match state.git.patch_id(mirror, base_oid, &pull.head.sha).await {
            Ok(patch) => patch,
            Err(err) => {
                warn!(
                    repo = %spec.full_name(),
                    installation = spec.installation_id,
                    pr = pull.number,
                    error = %error_chain(&err),
                    "cannot compute patch-id"
                );
                existing
                    .as_ref()
                    .map(|pr| pr.patch_id.clone())
                    .unwrap_or_default()
            }
        }
    } else {
        existing
            .as_ref()
            .map(|pr| pr.patch_id.clone())
            .unwrap_or_default()
    };

    let patch_changed = existing
        .as_ref()
        .map(|pr| pr.patch_id != patch)
        .unwrap_or(true);
    // Only the author moving the branch is a patch change for I7. A base
    // advance (for example a dependency landing) changes the patch-id without
    // changing the head; that must not void a manual enqueue.
    let head_changed = existing
        .as_ref()
        .is_some_and(|pr| pr.head_sha != pull.head.sha);
    // The bot rebases a dependent branch in place. That push changes both the
    // head and the base-relative diff (the landed dependency's commits are
    // dropped as patch-equivalent), but it is not an author push and must not
    // abort the attempt it belongs to.
    let bot_rebased = head_changed
        && existing.as_ref().is_some_and(|pr| {
            pr.tested_sha.as_deref() == Some(pull.head.sha.as_str())
                && pr.state().is_ok_and(|state| state.is_active())
        });

    let mut record = existing.clone().unwrap_or_else(|| PrRecord {
        author: pull.user.login.clone(),
        author_id: pull.user.id,
        base: config.base.clone(),
        head_ref: pull.head.r#ref.clone().unwrap_or_default(),
        head_sha: pull.head.sha.clone(),
        state: State::Candidate.as_u8(),
        base_oid: None,
        tested_sha: None,
        check_run_id: None,
        check_run_sha: None,
        run_id: None,
        patch_id: patch.clone(),
        enqueued_by: None,
        enqueued_by_id: None,
        enqueued_patch_id: None,
        attempts: 0,
        generation: 0,
        enqueued_at: 0,
        comment_id: None,
        last_run_at: None,
        last_run_id: None,
        last_error: None,
        updated_at: now,
    });

    record.author = pull.user.login.clone();
    record.author_id = pull.user.id;
    record.base = config.base.clone();
    record.head_ref = pull.head.r#ref.clone().unwrap_or_default();
    record.head_sha = pull.head.sha.clone();
    record.patch_id = patch.clone();
    if patch_changed
        && (!head_changed || bot_rebased)
        && record.enqueued_by.is_some()
        && record.enqueued_patch_id.as_deref() != Some(patch.as_str())
    {
        record.enqueued_patch_id = Some(patch.clone());
    }
    record.updated_at = now;
    state.storage.put_pr(spec.repo_id, pull.number, &record)?;

    // A changed patch aborts an active attempt and re-evaluates the enqueue,
    // unless the change is the bot's own in-place rebase.
    if patch_changed && !bot_rebased && record.state()?.is_active() {
        fail(state, spec, pull.number, "superseded by a push").await;
        record = state
            .storage
            .get_pr(spec.repo_id, pull.number)?
            .context("PR disappeared")?;
    }

    let excluded = config.excluded_by(&snapshot.labels);
    if let Some(label) = excluded {
        if record.state()? != State::Excluded {
            if record.state()?.is_active()
                && let Some(tested) = record.tested_sha.as_deref()
            {
                cleanup_dispatch_branch(state, spec, pull.number, tested).await;
            }
            state.storage.exclude(spec.repo_id, pull.number, now)?;
            comment_best_effort(
                state,
                spec,
                pull.number,
                &format!("anastome: excluded by label `{label}`."),
            )
            .await;
        }
        return Ok(());
    }

    if record.state()? == State::Excluded {
        state
            .storage
            .set_state(spec.repo_id, pull.number, State::Candidate, now)?;
        record = state
            .storage
            .get_pr(spec.repo_id, pull.number)?
            .context("PR disappeared")?;
    }

    if !managed_head || pull.draft {
        let state_now = record.state()?;
        if state_now.is_active()
            && let Some(tested) = record.tested_sha.as_deref()
        {
            cleanup_dispatch_branch(state, spec, pull.number, tested).await;
        }
        if state_now.is_active()
            && let Err(err) = complete_check_run(
                state,
                spec,
                &record,
                "cancelled",
                "anastome: PR is a draft",
                "The PR was converted to a draft.",
            )
            .await
        {
            warn!(
                repo = %spec.full_name(),
                installation = spec.installation_id,
                pr = pull.number,
                error = %error_chain(&err),
                "cannot cancel check run"
            );
        }
        if state_now != State::Candidate {
            state
                .storage
                .dequeue_for_draft(spec.repo_id, pull.number, now)?;
        }
        return Ok(());
    }

    // A manual enqueue is valid only for the patch it was issued for. Compare
    // against enqueued_patch_id, not the record's last-seen patch: an enqueue
    // can legitimately arrive before the push webhook updates the record.
    let enqueue_valid = record.enqueued_patch_id.as_deref() == Some(patch.as_str());
    let state_now = record.state()?;
    if record.enqueued_by.is_some()
        && !enqueue_valid
        && matches!(state_now, State::Queued | State::Failed | State::Candidate)
    {
        void_enqueue(state, spec, pull.number, now)?;
        record = state
            .storage
            .get_pr(spec.repo_id, pull.number)?
            .context("PR disappeared")?;
    }

    let auto = config.is_auto_author(&pull.user.login);
    let has_room = queue_depth(state, spec, &config.base)? < config.limits.max_queue;
    let state_now = record.state()?;
    if patch_changed && auto && auto_enqueue_on_patch_change(state_now, has_room) {
        state
            .storage
            .enqueue(spec.repo_id, pull.number, None, &patch, now)?;
        record = state
            .storage
            .get_pr(spec.repo_id, pull.number)?
            .context("PR disappeared")?;
    }

    if auto && matches!(record.state()?, State::Candidate) && has_room {
        state
            .storage
            .enqueue(spec.repo_id, pull.number, None, &patch, now)?;
    }

    Ok(())
}

/// Read each workflow at `sha` and return its declared `workflow_dispatch`
/// inputs. Undeclared inputs would make GitHub reject the whole dispatch.
async fn inspect_workflow_inputs(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    mirror: &std::path::Path,
    sha: &str,
    workflows: &[&WorkflowConfig],
) -> (Vec<Vec<String>>, DispatchNeeds) {
    let mut declared = Vec::new();
    let mut needs = DispatchNeeds::default();
    for workflow in workflows {
        let path = format!(".github/workflows/{}", workflow.file);
        let names: Vec<String> = match state.git.file_at(mirror, sha, &path).await {
            Ok(yaml) => match crate::github::declared_dispatch_inputs(&yaml) {
                Ok(names) => names,
                Err(err) => {
                    warn!(
                        repo = %spec.full_name(),
                        workflow = %workflow.file,
                        error = %error_chain(&err),
                        "cannot parse workflow dispatch inputs; dispatching without built-in inputs"
                    );
                    Vec::new()
                }
            },
            Err(err) => {
                warn!(
                    repo = %spec.full_name(),
                    workflow = %workflow.file,
                    error = %error_chain(&err),
                    "cannot read workflow file for dispatch inputs"
                );
                Vec::new()
            }
        };
        for name in &names {
            needs.scan_input_name(name);
        }
        declared.push(names);
    }
    (declared, needs)
}

/// Build the template context for one attempt. Only fetches the PR title or
/// reads git when a configured template actually references those values.
#[allow(clippy::too_many_arguments)]
async fn build_dispatch_context(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    mirror: &std::path::Path,
    number: u64,
    author: &str,
    head_ref: &str,
    head_sha: &str,
    title: Option<&str>,
    needs: DispatchNeeds,
) -> Result<DispatchContext> {
    let title = if needs.title {
        match title {
            Some(title) => title.to_owned(),
            None => {
                state
                    .github
                    .pull(spec.installation_id, &spec.owner, &spec.name, number)
                    .await?
                    .title
            }
        }
    } else {
        String::new()
    };
    let commit_message = if needs.commit {
        state.git.commit_message(mirror, head_sha).await?
    } else {
        String::new()
    };
    Ok(DispatchContext {
        title,
        commit_message,
        number,
        head_ref: head_ref.to_owned(),
        head_sha: head_sha.to_owned(),
        author: author.to_owned(),
    })
}

/// Report the result of a user-triggered `@anastome run` once all required
/// checks on the dispatched SHA are completed (or the CI timeout passes).
async fn report_user_run(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    config: &RepoConfig,
    number: u64,
    closed: bool,
) -> Result<()> {
    let Some(watch) = state.storage.get_watch(spec.repo_id, number)? else {
        return Ok(());
    };
    let checks = match state
        .github
        .checks(
            spec.installation_id,
            &spec.owner,
            &spec.name,
            &watch.head_sha,
        )
        .await
    {
        Ok(checks) => checks,
        Err(err) => {
            warn!(
                repo = %spec.full_name(),
                pr = number,
                sha = %watch.head_sha,
                error = %error_chain(&err),
                "cannot read checks for user run"
            );
            Vec::new()
        }
    };
    let checks = external_checks(state.app_slug(), &checks);
    // A user-triggered run dispatches every workflow, ignoring path filters.
    let required = config.ci.all_required_checks();
    let all_done = required.iter().all(|name| {
        checks
            .iter()
            .any(|check| &check.name == name && check.status == "completed")
    });
    let timed_out = now() - watch.requested_at > config.ci.timeout.as_secs() as i64;
    if !all_done && !timed_out && !closed {
        return Ok(());
    }

    let summary = format_check_summary(&checks, &required);
    let status = if closed && !all_done {
        "was interrupted by the PR closing".to_owned()
    } else if timed_out && !all_done {
        "timed out".to_owned()
    } else {
        match required_outcome(&checks, &required) {
            CheckOutcome::Success => "passed".to_owned(),
            CheckOutcome::Failed(name) => format!("failed (`{name}`)"),
            CheckOutcome::Pending => "did not finish".to_owned(),
        }
    };
    let mut body = format!("anastome: CI on {} {status}.", watch.head_sha);
    if let Some(summary) = summary {
        body.push_str("\n\n");
        body.push_str(&summary);
    }
    state
        .github
        .comment(spec.installation_id, &spec.owner, &spec.name, number, &body)
        .await?;
    if let Some(id) = watch.dispatch_comment_id
        && let Err(err) = state
            .github
            .delete_comment(spec.installation_id, &spec.owner, &spec.name, id)
            .await
    {
        warn!(
            repo = %spec.full_name(),
            installation = spec.installation_id,
            pr = number,
            comment = id,
            error = %error_chain(&err),
            "cannot delete dispatch comment"
        );
    }
    cleanup_dispatch_branch(state, spec, number, &watch.head_sha).await;
    state.storage.clear_watch(spec.repo_id, number)?;
    Ok(())
}

async fn ensure_check_run(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    number: u64,
    pr: &PrRecord,
    summary: &str,
) -> Result<()> {
    let Some(sha) = pr.tested_sha.as_deref() else {
        return Ok(());
    };
    let title = "anastome is testing this head";
    if let (Some(id), Some(existing)) = (pr.check_run_id, pr.check_run_sha.as_deref())
        && existing == sha
    {
        state
            .github
            .update_check_run(
                spec.installation_id,
                &CheckRunUpdate {
                    owner: &spec.owner,
                    repo: &spec.name,
                    id,
                    status: "in_progress",
                    conclusion: None,
                    details_url: None,
                    title,
                    summary,
                },
            )
            .await
            .context("reset check run")?;
        return Ok(());
    }
    let id = state
        .github
        .create_check_run(
            spec.installation_id,
            &CheckRunSpec {
                owner: &spec.owner,
                repo: &spec.name,
                name: CHECK_NAME,
                head_sha: sha,
                status: "in_progress",
                details_url: None,
                title,
                summary,
            },
        )
        .await
        .context("create check run")?;
    state
        .storage
        .set_check_run(spec.repo_id, number, id, sha, now())?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn publish_check_run(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    pr: &PrRecord,
    status: &str,
    conclusion: Option<&str>,
    details_url: Option<&str>,
    title: &str,
    summary: &str,
) -> Result<()> {
    let (Some(id), Some(sha)) = (pr.check_run_id, pr.check_run_sha.as_deref()) else {
        return Ok(());
    };
    if pr.tested_sha.as_deref() != Some(sha) {
        return Ok(());
    }
    state
        .github
        .update_check_run(
            spec.installation_id,
            &CheckRunUpdate {
                owner: &spec.owner,
                repo: &spec.name,
                id,
                status,
                conclusion,
                details_url,
                title,
                summary,
            },
        )
        .await
        .context("publish check run")?;
    Ok(())
}

async fn complete_check_run(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    pr: &PrRecord,
    conclusion: &str,
    title: &str,
    summary: &str,
) -> Result<()> {
    publish_check_run(
        state,
        spec,
        pr,
        "completed",
        Some(conclusion),
        None,
        title,
        summary,
    )
    .await
}

/// Refresh the in-progress gate check, e.g. to attach the dispatched run link.
async fn refresh_check_run(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    pr: &PrRecord,
    details_url: Option<&str>,
    title: &str,
    summary: &str,
) -> Result<()> {
    publish_check_run(
        state,
        spec,
        pr,
        "in_progress",
        None,
        details_url,
        title,
        summary,
    )
    .await
}

/// Check runs published by this App (the gate itself and the job mirrors).
fn is_own_check(app_slug: &str, check: &CheckRun) -> bool {
    check.app.as_ref().is_some_and(|app| app.slug == app_slug)
}

/// The checks GitHub actually reported for the tested head, without anastome's
/// own gate and mirror check runs. Only these are used for gating and summaries.
fn external_checks(app_slug: &str, checks: &[CheckRun]) -> Vec<CheckRun> {
    checks
        .iter()
        .filter(|check| !is_own_check(app_slug, check))
        .cloned()
        .collect()
}

/// Pick the most relevant check when several runs share a name (e.g. a stale
/// completed attempt and the current, still-running one).
fn prefer_check(current: &CheckRun, candidate: &CheckRun) -> bool {
    fn rank(status: &str) -> u8 {
        match status {
            "in_progress" => 3,
            "queued" | "pending" | "waiting" | "requested" => 2,
            _ => 1,
        }
    }
    rank(&candidate.status) > rank(&current.status)
        || (rank(&candidate.status) == rank(&current.status)
            && candidate.completed_at > current.completed_at)
}

/// Prefer the integrator's own details page; fall back to the GitHub check page.
fn origin_details_url(check: &CheckRun) -> Option<&str> {
    check.details_url.as_deref().or(check.html_url.as_deref())
}

/// Map a check run to the commit-status state GitHub accepts.
fn status_state(check: &CheckRun) -> &'static str {
    if check.status != "completed" {
        return "pending";
    }
    match check.conclusion.as_deref() {
        Some("success") | Some("neutral") | Some("skipped") => "success",
        Some("failure") | Some("timed_out") => "failure",
        Some("cancelled") | Some("action_required") | Some("stale") => "error",
        _ => "failure",
    }
}

fn status_description(check: &CheckRun) -> String {
    let text = if check.status == "completed" {
        check.conclusion.as_deref().unwrap_or("completed")
    } else {
        &check.status
    };
    text.chars().take(140).collect()
}

/// Publish a commit status per reported check on the tested head.
///
/// GitHub excludes job checks produced by `workflow_dispatch` from a pull
/// request's checks section. Check runs created by a third-party App do appear
/// there, but their row link always opens the GitHub check page instead of
/// `details_url`. Commit statuses use `target_url` for the Details link, so a
/// click lands directly on the original job.
async fn sync_mirrors(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    number: u64,
    pr: &PrRecord,
    checks: &[CheckRun],
) {
    let Some(sha) = pr.tested_sha.as_deref() else {
        return;
    };
    let external = external_checks(state.app_slug(), checks);

    // One mirror per name: prefer the run that is still in progress over a
    // stale completed one from an earlier attempt on the same head.
    let mut latest: HashMap<&str, &CheckRun> = HashMap::new();
    for check in &external {
        match latest.get(check.name.as_str()) {
            Some(current) if prefer_check(current, check) => {}
            _ => {
                latest.insert(check.name.as_str(), check);
            }
        }
    }

    let stored: HashMap<String, MirrorRecord> =
        match state.storage.list_mirrors(spec.repo_id, number) {
            Ok(stored) => stored.into_iter().collect(),
            Err(err) => {
                warn!(
                    repo = %spec.full_name(),
                    installation = spec.installation_id,
                    pr = number,
                    error = %error_chain(&err),
                    "cannot list mirror statuses"
                );
                return;
            }
        };

    for (name, check) in &latest {
        let name = *name;
        let details_url = origin_details_url(check).map(str::to_owned);
        if stored.get(name).is_some_and(|record| {
            record.sha == sha
                && record.status == check.status
                && record.conclusion == check.conclusion
                && record.details_url == details_url
        }) {
            continue;
        }
        let description = status_description(check);
        match state
            .github
            .create_status(
                spec.installation_id,
                &spec.owner,
                &spec.name,
                sha,
                name,
                status_state(check),
                details_url.as_deref(),
                &description,
            )
            .await
        {
            Ok(id) => {
                let record = MirrorRecord {
                    id,
                    sha: sha.to_owned(),
                    status: check.status.clone(),
                    conclusion: check.conclusion.clone(),
                    details_url,
                };
                if let Err(err) = state
                    .storage
                    .put_mirror(spec.repo_id, number, name, &record)
                {
                    warn!(
                        repo = %spec.full_name(),
                        pr = number,
                        check = name,
                        error = %error_chain(&err),
                        "cannot store mirror status"
                    );
                }
            }
            Err(err) => warn!(
                repo = %spec.full_name(),
                installation = spec.installation_id,
                pr = number,
                check = name,
                error = %error_chain(&err),
                "cannot publish mirror status"
            ),
        }
    }

    // Drop records from earlier heads. Statuses are immutable, so there is
    // nothing to update on the old SHA.
    for (name, record) in &stored {
        if record.sha != sha
            && !latest.contains_key(name.as_str())
            && let Err(err) = state.storage.remove_mirror(spec.repo_id, number, name)
        {
            warn!(
                repo = %spec.full_name(),
                pr = number,
                check = %name,
                error = %error_chain(&err),
                "cannot remove mirror status record"
            );
        }
    }
}

/// Refresh mirror statuses for PRs whose attempt has ended.
///
/// Non-required checks can still be running when a PR merges (or fails), and
/// the active reconcile no longer sees that PR. Without this, their mirrored
/// commit statuses would remain pending forever after the real check finishes.
async fn sync_terminal_mirrors(state: &Arc<AppState>, spec: &RepoSpec, config: &RepoConfig) {
    let prs = match state.storage.list_prs(spec.repo_id) {
        Ok(prs) => prs,
        Err(err) => {
            warn!(
                repo = %spec.full_name(),
                installation = spec.installation_id,
                error = %error_chain(&err),
                "cannot list PRs for terminal mirror sync"
            );
            return;
        }
    };
    for (number, pr) in prs {
        let Ok(pr_state) = pr.state() else {
            continue;
        };
        if pr_state.is_active() {
            continue;
        }
        let Some(sha) = pr.tested_sha.as_deref() else {
            continue;
        };
        let mirrors = match state.storage.list_mirrors(spec.repo_id, number) {
            Ok(mirrors) => mirrors,
            Err(err) => {
                warn!(
                    repo = %spec.full_name(),
                    pr = number,
                    error = %error_chain(&err),
                    "cannot list mirror statuses for terminal PR"
                );
                continue;
            }
        };
        if !mirrors
            .iter()
            .any(|(_, record)| record.status != "completed")
        {
            continue;
        }
        let checks = match state
            .github
            .checks(spec.installation_id, &spec.owner, &spec.name, sha)
            .await
        {
            Ok(checks) => checks,
            Err(err) => {
                warn!(
                    repo = %spec.full_name(),
                    installation = spec.installation_id,
                    pr = number,
                    sha,
                    error = %error_chain(&err),
                    "cannot read checks for terminal PR mirrors"
                );
                continue;
            }
        };
        sync_mirrors(state, spec, number, &pr, &checks).await;

        // Stop polling checks that never completed within the configured CI
        // window. Their pending status stays visible, but no longer costs an
        // API call on every tick.
        if now() - pr.updated_at > config.ci.timeout.as_secs() as i64
            && let Ok(remaining) = state.storage.list_mirrors(spec.repo_id, number)
        {
            for (name, record) in remaining {
                if record.status != "completed"
                    && let Err(err) = state.storage.remove_mirror(spec.repo_id, number, &name)
                {
                    warn!(
                        repo = %spec.full_name(),
                        pr = number,
                        check = name,
                        error = %error_chain(&err),
                        "cannot remove timed-out mirror status record"
                    );
                }
            }
        }
    }
}

async fn fail_check(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    number: u64,
    conclusion: &str,
    reason: &str,
) {
    let pr = match state.storage.get_pr(spec.repo_id, number) {
        Ok(Some(pr)) => pr,
        Ok(None) => return,
        Err(err) => {
            warn!(
                repo = %spec.full_name(),
                pr = number,
                error = %error_chain(&err),
                "cannot load PR to fail its check run"
            );
            return;
        }
    };
    if let Err(err) = complete_check_run(
        state,
        spec,
        &pr,
        conclusion,
        "anastome: attempt ended",
        reason,
    )
    .await
    {
        warn!(
            repo = %spec.full_name(),
            installation = spec.installation_id,
            pr = number,
            error = %error_chain(&err),
            "cannot complete check run"
        );
    }
}

fn queue_depth(state: &AppState, spec: &RepoSpec, base: &str) -> Result<usize> {
    Ok(state
        .storage
        .list_prs(spec.repo_id)?
        .into_iter()
        .filter(|(_, pr)| pr.base == base && pr.state == State::Queued.as_u8())
        .count())
}

/// Whether a changed patch should auto-enqueue a PR in this state. An active
/// attempt is already in the queue; in particular, an in-place bot rebase can
/// change the patch-id of an active PR and must not enqueue it a second time.
fn auto_enqueue_on_patch_change(state: State, has_room: bool) -> bool {
    !state.is_active() && (state == State::Queued || has_room)
}

fn void_enqueue(state: &AppState, spec: &RepoSpec, number: u64, now: i64) -> Result<()> {
    let mut pr = state
        .storage
        .get_pr(spec.repo_id, number)?
        .context("PR disappeared")?;
    if pr.state()?.is_active() {
        bail!("PR #{number} is active");
    }
    pr.state = State::Candidate.as_u8();
    pr.enqueued_by = None;
    pr.enqueued_by_id = None;
    pr.enqueued_patch_id = None;
    pr.updated_at = now;
    state.storage.put_pr(spec.repo_id, number, &pr)
}

fn actions_run_url(spec: &RepoSpec, run_id: u64) -> String {
    format!(
        "https://github.com/{}/{}/actions/runs/{run_id}",
        spec.owner, spec.name
    )
}

/// Find the Actions run produced by the dispatch so the gate's Details button
/// can link to it. `workflow_dispatch` sometimes returns no run id.
async fn resolve_dispatched_run(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    branch: &str,
    tested: &str,
    run_id: Option<u64>,
) -> (Option<u64>, Option<String>) {
    if let Some(id) = run_id {
        return (Some(id), Some(actions_run_url(spec, id)));
    }
    match state
        .github
        .latest_run_for(
            spec.installation_id,
            &spec.owner,
            &spec.name,
            branch,
            tested,
        )
        .await
    {
        Ok(Some(run)) => {
            let url = run
                .html_url
                .clone()
                .unwrap_or_else(|| actions_run_url(spec, run.id));
            (Some(run.id), Some(url))
        }
        Ok(None) => (None, None),
        Err(err) => {
            warn!(
                repo = %spec.full_name(),
                installation = spec.installation_id,
                sha = tested,
                error = %error_chain(&err),
                "cannot resolve dispatched run"
            );
            (None, None)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DependencyStatus {
    Satisfied,
    Waiting(u64),
    Broken(u64),
}

/// Resolve whether a queued PR may start. GitHub is the source of truth: a
/// dependency is satisfied only once it is merged, not merely enqueued.
async fn dependency_status(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    number: u64,
    cache: &mut HashMap<u64, DependencyStatus>,
) -> Result<DependencyStatus> {
    let Some(record) = state.storage.get_dependency(spec.repo_id, number)? else {
        return Ok(DependencyStatus::Satisfied);
    };
    let on = record.on;
    if on == number {
        return Ok(DependencyStatus::Broken(on));
    }
    if let Some(status) = cache.get(&on) {
        return Ok(*status);
    }
    let status = match state
        .github
        .pull(spec.installation_id, &spec.owner, &spec.name, on)
        .await
    {
        Ok(pull) if pull.merged => DependencyStatus::Satisfied,
        Ok(pull) if pull.state.eq_ignore_ascii_case("open") => DependencyStatus::Waiting(on),
        Ok(_) => DependencyStatus::Broken(on),
        Err(err) if error_status(&err) == Some(404) => DependencyStatus::Broken(on),
        Err(err) => {
            warn!(
                repo = %spec.full_name(),
                installation = spec.installation_id,
                pr = number,
                dependency = on,
                error = %error_chain(&err),
                "cannot read dependency; retrying next tick"
            );
            DependencyStatus::Waiting(on)
        }
    };
    cache.insert(on, status);
    Ok(status)
}

async fn next_queued_fallback(
    state: &Arc<AppState>,
    spec: &RepoSpec,
) -> Result<Option<(u64, PrRecord, RepoConfig)>> {
    let mut queued: Vec<(u64, PrRecord)> = state
        .storage
        .list_prs(spec.repo_id)?
        .into_iter()
        .filter(|(_, pr)| pr.state == State::Queued.as_u8())
        .collect();
    queued.sort_unstable_by_key(|(number, pr)| (pr.enqueued_at, *number));

    let mut dependency_cache = HashMap::new();
    for (number, pr) in queued {
        let config = match config_for_commit(state, spec, &pr.head_sha).await {
            Ok(config) => config,
            Err(err) if invalid_config(&err).is_some() => {
                report_config_problem_on(state, spec, number, &err).await;
                continue;
            }
            Err(err) if error_status(&err) == Some(404) => {
                debug!(
                    repo = %spec.full_name(),
                    pr = number,
                    "queued PR has no config at its head; skipping"
                );
                continue;
            }
            Err(err) => {
                warn!(
                    repo = %spec.full_name(),
                    pr = number,
                    error = %error_chain(&err),
                    "cannot load config for queued PR"
                );
                continue;
            }
        };
        if config.base != pr.base {
            continue;
        }
        match dependency_status(state, spec, number, &mut dependency_cache).await? {
            DependencyStatus::Satisfied => return Ok(Some((number, pr, config))),
            DependencyStatus::Waiting(on) => {
                debug!(
                    repo = %spec.full_name(),
                    pr = number,
                    dependency = on,
                    "PR is waiting for its dependency"
                );
            }
            DependencyStatus::Broken(on) => {
                fail(
                    state,
                    spec,
                    number,
                    &format!("dependency #{on} was closed without merging"),
                )
                .await;
            }
        }
    }
    Ok(None)
}

async fn advance(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    base_config: Option<&RepoConfig>,
    mirror: &std::path::Path,
) -> Result<()> {
    let (number, pr, config) = if let Some(config) = base_config {
        if let Some(number) = state.storage.active(spec.repo_id, &config.base)? {
            let pr = state
                .storage
                .get_pr(spec.repo_id, number)?
                .context("active PR disappeared")?;
            return step(state, spec, config, mirror, number, pr)
                .await
                .with_context(|| format!("advance PR #{number}"));
        }

        let mut dependency_cache = HashMap::new();
        let mut next = None;
        for (number, pr) in state.storage.queued(spec.repo_id, &config.base)? {
            match dependency_status(state, spec, number, &mut dependency_cache).await? {
                DependencyStatus::Satisfied => {
                    next = Some((number, pr));
                    break;
                }
                DependencyStatus::Waiting(on) => {
                    debug!(
                        repo = %spec.full_name(),
                        pr = number,
                        dependency = on,
                        "PR is waiting for its dependency"
                    );
                }
                DependencyStatus::Broken(on) => {
                    fail(
                        state,
                        spec,
                        number,
                        &format!("dependency #{on} was closed without merging"),
                    )
                    .await;
                }
            }
        }
        let Some((number, pr)) = next else {
            return Ok(());
        };
        (number, pr, config.clone())
    } else {
        // A leftover active attempt may be on any base. Resolve its own head
        // config before stepping it.
        for (base, number) in state.storage.list_active(spec.repo_id)? {
            let pr = state
                .storage
                .get_pr(spec.repo_id, number)?
                .context("active PR disappeared")?;
            let config = match config_for_commit(state, spec, &pr.head_sha).await {
                Ok(config) => config,
                Err(err) if invalid_config(&err).is_some() => {
                    report_config_problem_on(state, spec, number, &err).await;
                    state.storage.clear_active(spec.repo_id, &base)?;
                    continue;
                }
                Err(err) if error_status(&err) == Some(404) => {
                    warn!(
                        repo = %spec.full_name(),
                        pr = number,
                        "active PR has no config at its head; clearing active attempt"
                    );
                    state.storage.clear_active(spec.repo_id, &base)?;
                    continue;
                }
                Err(err) => {
                    warn!(
                        repo = %spec.full_name(),
                        pr = number,
                        error = %error_chain(&err),
                        "cannot load config for active PR"
                    );
                    continue;
                }
            };
            return step(state, spec, &config, mirror, number, pr)
                .await
                .with_context(|| format!("advance PR #{number}"));
        }

        let Some((number, pr, config)) = next_queued_fallback(state, spec).await? else {
            return Ok(());
        };
        (number, pr, config)
    };
    let token = state.github.token(spec.installation_id).await?;
    let base_oid = state
        .git
        .remote_tip(mirror, &config.base)
        .await
        .with_context(|| format!("resolve base {} for PR #{number}", config.base))?;

    let head = pr.head_sha.clone();
    let head_repo = state
        .storage
        .get_head(spec.repo_id, number)?
        .and_then(|head| head.repo_full_name);
    let is_fork = head_repo
        .as_deref()
        .is_some_and(|repo| !repo.eq_ignore_ascii_case(&spec.full_name()));
    if !state.git.has_commit(mirror, &head).await? {
        fetch_head(state, spec, mirror, &token, is_fork, number)
            .await
            .with_context(|| format!("fetch head for PR #{number}"))?;
    }
    let outcome = match state
        .git
        .rebase_onto(mirror, &head, &base_oid, &config.committer)
        .await
    {
        Ok(outcome) => outcome,
        Err(err) => {
            fail(
                state,
                spec,
                number,
                &format!("rebase failed: {}", error_chain(&err)),
            )
            .await;
            return Ok(());
        }
    };
    let tested = match outcome {
        RebaseOutcome::UpToDate => head.clone(),
        RebaseOutcome::Rewritten(sha) => {
            if let Err(err) = push_head_branch(
                state,
                spec,
                head_repo.as_deref(),
                &token,
                mirror,
                &pr.head_ref,
                &head,
                &sha,
            )
            .await
            {
                fail(
                    state,
                    spec,
                    number,
                    &format!("cannot push the rebased branch: {}", error_chain(&err)),
                )
                .await;
                return Ok(());
            }
            sha
        }
        RebaseOutcome::Empty => {
            fail(state, spec, number, "PR has no commits").await;
            return Ok(());
        }
        RebaseOutcome::Conflict => {
            fail(state, spec, number, "rebase conflict; resolve it and push").await;
            return Ok(());
        }
    };

    state
        .storage
        .begin_attempt(spec.repo_id, number, &base_oid, &head, &tested, now())?;
    let pr = state
        .storage
        .get_pr(spec.repo_id, number)?
        .context("PR disappeared")?;
    step(state, spec, &config, mirror, number, pr)
        .await
        .with_context(|| format!("advance PR #{number}"))
}

async fn step(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    config: &RepoConfig,
    mirror: &std::path::Path,
    number: u64,
    pr: PrRecord,
) -> Result<()> {
    let now = now();
    match pr.state()? {
        State::Rebasing | State::Dispatching => {
            let Some(tested) = pr.tested_sha.clone() else {
                fail(state, spec, number, "attempt without tested_sha").await;
                return Ok(());
            };
            let Some(base_oid) = pr.base_oid.clone() else {
                fail(state, spec, number, "attempt without base_oid").await;
                return Ok(());
            };
            let summary = format!("Base tip `{base_oid}`; testing `{tested}`.");
            if let Err(err) = ensure_check_run(state, spec, number, &pr, &summary).await {
                fail(
                    state,
                    spec,
                    number,
                    &format!("cannot publish check run: {}", error_chain(&err)),
                )
                .await;
                return Ok(());
            }
            let changed = state.git.changed_paths(mirror, &base_oid, &tested).await?;
            let workflows = config.ci.workflows_for(&changed);
            let (declared_inputs, input_needs) =
                inspect_workflow_inputs(state, spec, mirror, &tested, &workflows).await;
            let ctx = build_dispatch_context(
                state,
                spec,
                mirror,
                number,
                &pr.author,
                &pr.head_ref,
                &tested,
                None,
                input_needs,
            )
            .await?;
            let is_fork = is_fork_head(state, spec, number);
            let dispatch_ref = if is_fork {
                // workflow_dispatch only accepts a ref in the base repository.
                // Point a temporary branch at the exact tested commit and
                // dispatch that; the PR branch itself lives in the fork.
                let token = state.github.token(spec.installation_id).await?;
                let branch = fork_dispatch_branch(number, &tested);
                if let Err(err) = state
                    .git
                    .push_branch_force(mirror, &token, &branch, &tested)
                    .await
                {
                    fail(
                        state,
                        spec,
                        number,
                        &format!(
                            "cannot create dispatch branch `{branch}`: {}",
                            error_chain(&err)
                        ),
                    )
                    .await;
                    return Ok(());
                }
                branch
            } else {
                pr.head_ref.clone()
            };
            let mut run_id = None;
            for (workflow, declared) in workflows.iter().zip(&declared_inputs) {
                let inputs = ctx.inputs_for(declared.iter().map(String::as_str));
                match state
                    .github
                    .dispatch(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        &workflow.file,
                        &dispatch_ref,
                        &inputs,
                    )
                    .await
                {
                    Ok(id) => run_id = id.or(run_id),
                    Err(err) => {
                        fail(
                            state,
                            spec,
                            number,
                            &format!(
                                "cannot dispatch `{}`: {}",
                                workflow.file,
                                dispatch_failure(&err)
                            ),
                        )
                        .await;
                        return Ok(());
                    }
                }
            }
            let (run_id, run_url) = if workflows.is_empty() {
                (None, None)
            } else {
                resolve_dispatched_run(state, spec, &dispatch_ref, &tested, run_id).await
            };
            state
                .storage
                .set_run(spec.repo_id, number, run_id, State::Testing, now)?;
            if let Some(run_url) = run_url {
                let refreshed = state
                    .storage
                    .get_pr(spec.repo_id, number)?
                    .context("PR disappeared")?;
                let title = "anastome: CI is running";
                let names = workflows
                    .iter()
                    .map(|workflow| workflow.file.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let summary = format!(
                    "Dispatched {names} on `{tested}`. Open the run for live logs and jobs."
                );
                if let Err(err) =
                    refresh_check_run(state, spec, &refreshed, Some(&run_url), title, &summary)
                        .await
                {
                    warn!(
                        repo = %spec.full_name(),
                        installation = spec.installation_id,
                        pr = number,
                        error = %error_chain(&err),
                        "cannot attach run link to check run"
                    );
                }
            }
            Ok(())
        }
        State::Testing => {
            let tested = pr
                .tested_sha
                .clone()
                .context("attempt without tested_sha")?;
            let base_oid = pr.base_oid.clone().context("attempt without base_oid")?;
            let changed = state.git.changed_paths(mirror, &base_oid, &tested).await?;
            let required = config.ci.required_checks_for(&changed);
            let checks = state
                .github
                .checks(spec.installation_id, &spec.owner, &spec.name, &tested)
                .await?;
            sync_mirrors(state, spec, number, &pr, &checks).await;
            let checks = external_checks(state.app_slug(), &checks);
            let summary = format_check_summary(&checks, &required);
            if now - pr.updated_at > config.ci.timeout.as_secs() as i64 {
                fail_with_detail(state, spec, number, "CI timed out", summary.as_deref()).await;
                return Ok(());
            }
            let outcome = required_outcome(&checks, &required);
            match outcome {
                CheckOutcome::Pending => Ok(()),
                CheckOutcome::Failed(name) => {
                    fail_with_detail(
                        state,
                        spec,
                        number,
                        &format!("required check `{name}` failed"),
                        summary.as_deref(),
                    )
                    .await;
                    Ok(())
                }
                CheckOutcome::Success => {
                    state
                        .storage
                        .set_state(spec.repo_id, number, State::Merging, now)?;
                    Ok(())
                }
            }
        }
        State::Merging => {
            let tested = pr
                .tested_sha
                .clone()
                .context("attempt without tested_sha")?;
            let base_oid = pr.base_oid.clone().context("attempt without base_oid")?;
            let token = state.github.token(spec.installation_id).await?;
            let mirror = state
                .git
                .ensure_mirror(&spec.owner, &spec.name, &token)
                .await
                .with_context(|| format!("prepare mirror for {}", spec.full_name()))?;
            state
                .git
                .fetch(&mirror, &token)
                .await
                .with_context(|| format!("fetch {}", spec.full_name()))?;
            let changed = state.git.changed_paths(&mirror, &base_oid, &tested).await?;
            let required = config.ci.required_checks_for(&changed);
            let tip = state
                .git
                .remote_tip(&mirror, &config.base)
                .await
                .with_context(|| format!("resolve {}/{}", spec.full_name(), config.base))?;
            if tip != base_oid {
                return requeue(state, spec, config, number, "base moved").await;
            }
            if !state.git.is_linear(&mirror, &base_oid, &tested).await? {
                return requeue(state, spec, config, number, "head is not linear").await;
            }

            let summary = format!(
                "Required checks passed. Head `{tested}` is on base tip `{base_oid}` and the feature branch has no merge commits."
            );
            if let Err(err) =
                complete_check_run(state, spec, &pr, "success", "Ready to merge", &summary).await
            {
                fail(
                    state,
                    spec,
                    number,
                    &format!("cannot publish check run: {}", error_chain(&err)),
                )
                .await;
                return Ok(());
            }

            match state
                .github
                .merge(
                    spec.installation_id,
                    &spec.owner,
                    &spec.name,
                    number,
                    &tested,
                )
                .await?
            {
                MergeOutcome::Merged { sha } => {
                    cleanup_dispatch_branch(state, spec, number, &tested).await;
                    state.storage.finish_attempt(
                        spec.repo_id,
                        number,
                        State::Merged,
                        Some("merged"),
                        None,
                        now,
                    )?;
                    mark_merged(state, spec, config, number).await;
                    // The merge commit is only on the remote until we fetch.
                    // Without the commit the audit can only report a bad
                    // object, which is a fetch failure, not an I5 violation.
                    let mut audited_ok = false;
                    if let Err(err) = state.git.fetch(&mirror, &token).await {
                        warn!(
                            repo = %spec.full_name(),
                            installation = spec.installation_id,
                            pr = number,
                            error = %error_chain(&err),
                            "post-merge fetch failed; skipping I5 audit"
                        );
                    } else {
                        match state.git.audit_merge(&mirror, &sha, &base_oid).await {
                            Ok(_) => audited_ok = true,
                            Err(err) => {
                                error!(
                                    repo = %spec.full_name(),
                                    pr = number,
                                    merge = %sha,
                                    error = %error_chain(&err),
                                    "I5 audit failed"
                                );
                                comment_best_effort(
                                    state,
                                    spec,
                                    number,
                                    &format!(
                                        "anastome: **audit failed** for merge {sha}: {}. \
                                         The semi-linear invariant may have been violated.",
                                        error_chain(&err)
                                    ),
                                )
                                .await;
                            }
                        }
                    }

                    let checks = match state
                        .github
                        .checks(spec.installation_id, &spec.owner, &spec.name, &tested)
                        .await
                    {
                        Ok(checks) => checks,
                        Err(err) => {
                            warn!(
                                repo = %spec.full_name(),
                                pr = number,
                                sha = %tested,
                                error = %error_chain(&err),
                                "cannot read checks for the merge summary"
                            );
                            Vec::new()
                        }
                    };
                    let checks = external_checks(state.app_slug(), &checks);
                    let mut body = format!("anastome: merged as {sha} (tested head {tested}).");
                    if let Some(summary) = format_check_summary(&checks, &required) {
                        body.push_str("\n\n");
                        body.push_str(&summary);
                    }
                    if audited_ok {
                        body.push_str("\n\nAudit: semi-linear shape verified.");
                    }
                    clear_status(state, spec, number).await;
                    comment_best_effort(state, spec, number, &body).await;
                    Ok(())
                }
                MergeOutcome::HeadMoved => requeue(state, spec, config, number, "head moved").await,
                MergeOutcome::Rejected { status, message } => {
                    if message.contains("Base branch")
                        || message.to_ascii_lowercase().contains("up to date")
                    {
                        return requeue(state, spec, config, number, "base moved").await;
                    }
                    let reason = if message.is_empty() {
                        format!("merge rejected by GitHub (HTTP {status}) without a message")
                    } else if status == 0 {
                        format!("merge rejected: {message}")
                    } else {
                        format!("merge rejected (HTTP {status}): {message}")
                    };
                    fail(state, spec, number, &reason).await;
                    Ok(())
                }
            }
        }
        State::Queued | State::Candidate | State::Failed | State::Merged | State::Excluded => {
            Ok(())
        }
    }
}

async fn requeue(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    config: &RepoConfig,
    number: u64,
    reason: &str,
) -> Result<()> {
    let now = now();
    let mut pr = state
        .storage
        .get_pr(spec.repo_id, number)?
        .context("PR disappeared")?;
    if let Some(tested) = pr.tested_sha.as_deref() {
        cleanup_dispatch_branch(state, spec, number, tested).await;
    }
    if let Err(err) =
        complete_check_run(state, spec, &pr, "cancelled", "anastome: retesting", reason).await
    {
        warn!(
            repo = %spec.full_name(),
            installation = spec.installation_id,
            pr = number,
            error = %error_chain(&err),
            "cannot cancel check run"
        );
    }
    if pr.attempts + 1 >= config.limits.max_attempts {
        fail(
            state,
            spec,
            number,
            &format!(
                "giving up after {} attempts: {reason}",
                config.limits.max_attempts
            ),
        )
        .await;
        return Ok(());
    }
    pr.state = State::Queued.as_u8();
    pr.attempts = pr.attempts.saturating_add(1);
    pr.updated_at = now;
    pr.last_error = Some(reason.to_owned());
    state.storage.put_pr(spec.repo_id, number, &pr)?;
    clear_active(state, spec, number)?;
    Ok(())
}

fn clear_active(state: &AppState, spec: &RepoSpec, number: u64) -> Result<()> {
    if let Some(pr) = state.storage.get_pr(spec.repo_id, number)? {
        state.storage.finish_attempt(
            spec.repo_id,
            number,
            State::Queued,
            Some("requeued"),
            pr.last_error.as_deref(),
            now(),
        )?;
    }
    Ok(())
}

async fn post_status(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    number: u64,
    body: &str,
) -> Result<u64> {
    let id = state
        .github
        .comment(spec.installation_id, &spec.owner, &spec.name, number, body)
        .await?;
    state.storage.add_comment_id(spec.repo_id, number, id)?;
    Ok(id)
}

/// Post a comment that is useful but not essential to the transition. A failed
/// API call is logged rather than silently dropped with `.ok()`.
async fn comment_best_effort(state: &Arc<AppState>, spec: &RepoSpec, number: u64, body: &str) {
    if let Err(err) = state
        .github
        .comment(spec.installation_id, &spec.owner, &spec.name, number, body)
        .await
    {
        warn!(
            repo = %spec.full_name(),
            pr = number,
            error = %error_chain(&err),
            "cannot post comment"
        );
    }
}

fn label_name(prefix: &str, suffix: &str) -> String {
    format!("{prefix}-{suffix}")
}

fn managed_labels(prefix: &str) -> [String; LABEL_SUFFIXES.len()] {
    LABEL_SUFFIXES.map(|suffix| label_name(prefix, suffix))
}

/// The label set a PR should carry for its persisted state. Labels are additive
/// phases: an active PR keeps `-queue` and gains `-checks` while CI runs.
fn desired_labels(state: State, prefix: &str) -> Vec<String> {
    match state {
        State::Candidate | State::Excluded => Vec::new(),
        State::Queued | State::Rebasing | State::Dispatching => {
            vec![label_name(prefix, LABEL_QUEUE)]
        }
        State::Testing | State::Merging => vec![
            label_name(prefix, LABEL_QUEUE),
            label_name(prefix, LABEL_CHECKS),
        ],
        State::Failed => vec![label_name(prefix, LABEL_FAILED)],
        State::Merged => vec![label_name(prefix, LABEL_MERGED)],
    }
}

/// Compute the label diff. Only managed labels are ever removed; unrelated
/// labels on the PR are never touched. GitHub compares label names
/// case-insensitively.
fn label_changes(
    current: &[String],
    desired: &[String],
    managed: &[String],
) -> (Vec<String>, Vec<String>) {
    let current: HashSet<String> = current.iter().map(|l| l.to_ascii_lowercase()).collect();
    let desired_lower: HashSet<String> = desired.iter().map(|l| l.to_ascii_lowercase()).collect();
    let adds = desired
        .iter()
        .filter(|label| !current.contains(&label.to_ascii_lowercase()))
        .cloned()
        .collect();
    let removes = managed
        .iter()
        .filter(|label| {
            current.contains(&label.to_ascii_lowercase())
                && !desired_lower.contains(&label.to_ascii_lowercase())
        })
        .cloned()
        .collect();
    (adds, removes)
}

fn label_meta(suffix: &str) -> (&'static str, &'static str) {
    match suffix {
        LABEL_QUEUE => ("1d76db", "In the anastome merge queue."),
        LABEL_CHECKS => ("fbca04", "anastome is testing this PR."),
        LABEL_FAILED => ("d73a4a", "anastome evicted this PR; it needs attention."),
        _ => ("6f42c1", "Merged by anastome."),
    }
}

/// Create the managed labels lazily, once per repository and prefix.
async fn ensure_labels(state: &Arc<AppState>, spec: &RepoSpec, prefix: &str) {
    let key = (spec.repo_id, prefix.to_owned());
    if state.labels_ready.lock().await.contains(&key) {
        return;
    }
    let mut ready = true;
    for suffix in LABEL_SUFFIXES {
        let name = label_name(prefix, suffix);
        let (color, description) = label_meta(suffix);
        if let Err(err) = state
            .github
            .ensure_label(
                spec.installation_id,
                &spec.owner,
                &spec.name,
                &name,
                color,
                description,
            )
            .await
        {
            warn!(
                repo = %spec.full_name(),
                label = %name,
                error = %error_chain(&err),
                "cannot create label"
            );
            ready = false;
        }
    }
    if ready {
        state.labels_ready.lock().await.insert(key);
    }
}

async fn apply_labels(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    config: &RepoConfig,
    number: u64,
    adds: &[String],
    removes: &[String],
) {
    if !config.labels.enabled || (adds.is_empty() && removes.is_empty()) {
        return;
    }
    if !adds.is_empty() {
        ensure_labels(state, spec, &config.labels.prefix).await;
        if let Err(err) = state
            .github
            .add_labels(spec.installation_id, &spec.owner, &spec.name, number, adds)
            .await
        {
            warn!(
                repo = %spec.full_name(),
                pr = number,
                labels = %adds.join(", "),
                error = %error_chain(&err),
                "cannot add labels"
            );
            // 422 usually means a label was deleted between creation and use;
            // forget the cache so the next reconcile recreates it.
            if error_status(&err) == Some(422) {
                state
                    .labels_ready
                    .lock()
                    .await
                    .remove(&(spec.repo_id, config.labels.prefix.clone()));
            }
        }
    }
    for label in removes {
        if let Err(err) = state
            .github
            .remove_label(spec.installation_id, &spec.owner, &spec.name, number, label)
            .await
        {
            warn!(
                repo = %spec.full_name(),
                pr = number,
                label = %label,
                error = %error_chain(&err),
                "cannot remove label"
            );
        }
    }
}

async fn sync_labels(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    config: &RepoConfig,
    number: u64,
    current: &[String],
    pr_state: State,
) {
    if !config.labels.enabled {
        return;
    }
    let desired = desired_labels(pr_state, &config.labels.prefix);
    let managed = managed_labels(&config.labels.prefix);
    let (adds, removes) = label_changes(current, &desired, &managed);
    apply_labels(state, spec, config, number, &adds, &removes).await;
}

/// A merged PR leaves the open set, so the merge path (not `reconcile_pull`)
/// applies its terminal label.
async fn mark_merged(state: &Arc<AppState>, spec: &RepoSpec, config: &RepoConfig, number: u64) {
    let merged = label_name(&config.labels.prefix, LABEL_MERGED);
    let removes: Vec<String> = managed_labels(&config.labels.prefix)
        .into_iter()
        .filter(|label| label != &merged)
        .collect();
    apply_labels(
        state,
        spec,
        config,
        number,
        std::slice::from_ref(&merged),
        &removes,
    )
    .await;
}

/// Strip managed labels from a PR that closed without being merged. When the
/// PR *was* merged, `-merged` is left alone so this handler cannot race the
/// merge path that owns it.
async fn clear_labels(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    config: &RepoConfig,
    number: u64,
    keep_merged: bool,
) {
    let merged = label_name(&config.labels.prefix, LABEL_MERGED);
    let removes: Vec<String> = managed_labels(&config.labels.prefix)
        .into_iter()
        .filter(|label| !(keep_merged && label == &merged))
        .collect();
    apply_labels(state, spec, config, number, &[], &removes).await;
}

/// Remove anastome's labels when a PR closes, so a closed or abandoned PR does
/// not keep advertising a queue slot.
pub async fn handle_closed(state: Arc<AppState>, payload: &Value) {
    let Some(repo_id) = payload["repository"]["id"].as_u64() else {
        return;
    };
    let Some(number) = payload["pull_request"]["number"].as_u64() else {
        return;
    };
    let merged = payload["pull_request"]["merged"].as_bool().unwrap_or(false);
    let spec = {
        let specs = state.repos.read().await;
        specs.iter().find(|spec| spec.repo_id == repo_id).cloned()
    };
    let Some(spec) = spec else {
        return;
    };
    if let Ok(Some(pr)) = state.storage.get_pr(spec.repo_id, number)
        && let Some(tested) = pr.tested_sha.as_deref()
    {
        cleanup_dispatch_branch(&state, &spec, number, tested).await;
    }
    let head_sha = payload
        .pointer("/pull_request/head/sha")
        .and_then(Value::as_str);
    let config = match config_for_pr(&state, &spec, number, head_sha).await {
        Ok(config) => config,
        Err(err) => {
            warn!(
                repo = %spec.full_name(),
                pr = number,
                error = %error_chain(&err),
                "cannot load config to clear labels"
            );
            return;
        }
    };
    clear_labels(&state, &spec, &config, number, merged).await;
}

const DISPATCH_HINT: &str = "Check that the workflow exists on the base branch, \
is enabled, and declares a `workflow_dispatch:` trigger.";

fn dispatch_failure(err: &anyhow::Error) -> String {
    let mut reason = error_chain(err);
    if matches!(error_status(err), Some(404 | 422)) {
        reason.push_str("\n\n");
        reason.push_str(DISPATCH_HINT);
    }
    reason
}

async fn clear_status(state: &Arc<AppState>, spec: &RepoSpec, number: u64) {
    match state.storage.take_comment_ids(spec.repo_id, number) {
        Ok(ids) => {
            for id in ids {
                if let Err(err) = state
                    .github
                    .delete_comment(spec.installation_id, &spec.owner, &spec.name, id)
                    .await
                {
                    warn!(
                        repo = %spec.full_name(),
                        pr = number,
                        comment = id,
                        error = %error_chain(&err),
                        "cannot delete status comment"
                    );
                }
            }
        }
        Err(err) => {
            warn!(
                repo = %spec.full_name(),
                pr = number,
                error = %error_chain(&err),
                "cannot take status comments"
            )
        }
    }
}

async fn fail(state: &Arc<AppState>, spec: &RepoSpec, number: u64, reason: &str) {
    fail_with_detail(state, spec, number, reason, None).await;
}

async fn fail_with_detail(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    number: u64,
    reason: &str,
    detail: Option<&str>,
) {
    if let Ok(Some(pr)) = state.storage.get_pr(spec.repo_id, number)
        && let Some(tested) = pr.tested_sha.as_deref()
    {
        cleanup_dispatch_branch(state, spec, number, tested).await;
    }
    // Reasons can contain GitHub's API message or git stderr. Mask anything
    // credential-shaped before it is stored, published as a check, or posted.
    let reason = redact_secrets(reason);
    let detail = detail.map(redact_secrets);
    if let Err(err) = state.storage.finish_attempt(
        spec.repo_id,
        number,
        State::Failed,
        Some(&reason),
        Some(&reason),
        now(),
    ) {
        warn!(
            repo = %spec.full_name(),
            pr = number,
            error = %error_chain(&err),
            "cannot record failed attempt"
        );
    }
    fail_check(state, spec, number, "failure", &reason).await;
    let mut body = format!("anastome: {reason}");
    if let Some(detail) = &detail {
        body.push_str("\n\n");
        body.push_str(detail);
    }
    clear_status(state, spec, number).await;
    comment_best_effort(state, spec, number, &body).await;
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CheckOutcome {
    Pending,
    Failed(String),
    Success,
}

fn required_outcome(checks: &[CheckRun], required: &[String]) -> CheckOutcome {
    for name in required {
        let Some(check) = checks.iter().find(|check| &check.name == name) else {
            return CheckOutcome::Pending;
        };
        if check.status != "completed" {
            return CheckOutcome::Pending;
        }
        match check.conclusion.as_deref() {
            Some("success") | Some("neutral") | Some("skipped") => {}
            _ => return CheckOutcome::Failed(name.clone()),
        }
    }
    CheckOutcome::Success
}

fn format_check_summary(checks: &[CheckRun], required: &[String]) -> Option<String> {
    if required.is_empty() {
        return None;
    }
    let mut lines = Vec::with_capacity(required.len());
    for name in required {
        let line = match checks.iter().find(|check| &check.name == name) {
            Some(check) => {
                let conclusion = check.conclusion.as_deref().unwrap_or("unknown");
                match &check.html_url {
                    Some(url) => format!("- `{name}`: {conclusion} — {url}"),
                    None => format!("- `{name}`: {conclusion}"),
                }
            }
            None => format!("- `{name}`: not reported"),
        };
        lines.push(line);
    }
    Some(format!("Checks:\n{}", lines.join("\n")))
}

fn snapshot(pull: &PullRequest) -> PrSnapshot {
    PrSnapshot {
        number: pull.number,
        author: pull.user.login.clone(),
        base: pull
            .base
            .r#ref
            .clone()
            .unwrap_or_else(|| pull.base.sha.clone()),
        head_ref: pull.head.r#ref.clone().unwrap_or_default(),
        head_sha: pull.head.sha.clone(),
        head_repo_full_name: pull.head.repo.as_ref().map(|repo| repo.full_name.clone()),
        maintainer_can_modify: pull.maintainer_can_modify,
        state: pull.state.clone(),
        draft: pull.draft,
        labels: pull.labels(),
    }
}

fn pull_is_fork(spec: &RepoSpec, pull: &PullRequest) -> bool {
    pull.head
        .repo
        .as_ref()
        .is_none_or(|repo| !repo.full_name.eq_ignore_ascii_case(&spec.full_name()))
}

fn is_fork_head(state: &AppState, spec: &RepoSpec, number: u64) -> bool {
    state
        .storage
        .get_head(spec.repo_id, number)
        .ok()
        .flatten()
        .and_then(|head| head.repo_full_name)
        .is_some_and(|repo| !repo.eq_ignore_ascii_case(&spec.full_name()))
}

async fn fetch_head(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    mirror: &std::path::Path,
    token: &str,
    is_fork: bool,
    number: u64,
) -> Result<()> {
    if is_fork {
        state.git.fetch_pull_head(mirror, token, number).await
    } else {
        state
            .git
            .fetch(mirror, token)
            .await
            .with_context(|| format!("fetch {}", spec.full_name()))
    }
}

async fn ensure_head_commit(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    mirror: &std::path::Path,
    token: &str,
    pull: &PullRequest,
) -> Result<()> {
    if state.git.has_commit(mirror, &pull.head.sha).await? {
        return Ok(());
    }
    fetch_head(
        state,
        spec,
        mirror,
        token,
        pull_is_fork(spec, pull),
        pull.number,
    )
    .await
}

async fn ensure_fork_head_fetched(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    mirror: &std::path::Path,
    token: &str,
    pull: &PullRequest,
) -> Result<()> {
    if !pull_is_fork(spec, pull) {
        return Ok(());
    }
    ensure_head_commit(state, spec, mirror, token, pull).await
}

fn fork_dispatch_branch(number: u64, sha: &str) -> String {
    format!("anastome-pr-{number}-{}", sha.get(..12).unwrap_or(sha))
}

/// Push a rewritten head to the branch's actual repository: `origin` for a
/// same-repository branch, or the fork URL for a fork branch. A fork push uses
/// the installation token for the fork if the App is installed there; otherwise
/// it falls back to the base installation token.
#[allow(clippy::too_many_arguments)]
async fn push_head_branch(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    head_repo: Option<&str>,
    token: &str,
    mirror: &std::path::Path,
    branch: &str,
    expected: &str,
    new_sha: &str,
) -> Result<()> {
    if new_sha == expected {
        return Ok(());
    }
    let base = spec.full_name();
    let Some(head_repo) = head_repo.filter(|repo| !repo.eq_ignore_ascii_case(&base)) else {
        return state
            .git
            .push_lease(mirror, token, branch, expected, new_sha)
            .await;
    };
    let (owner, name) = head_repo
        .split_once('/')
        .with_context(|| format!("invalid head repository `{head_repo}`"))?;
    let head_token = match state.github.installation_id(owner, name).await {
        Ok(id) => Some(state.github.token(id).await?),
        Err(_) => None,
    };
    let token = head_token.as_deref().unwrap_or(token);
    let remote = format!("https://github.com/{head_repo}.git");
    state
        .git
        .push_lease_to(mirror, token, &remote, branch, expected, new_sha)
        .await
}

async fn cleanup_dispatch_branch(
    state: &Arc<AppState>,
    spec: &RepoSpec,
    number: u64,
    tested: &str,
) {
    if !is_fork_head(state, spec, number) {
        return;
    }
    let branch = fork_dispatch_branch(number, tested);
    if let Err(err) = state
        .github
        .delete_branch(spec.installation_id, &spec.owner, &spec.name, &branch)
        .await
    {
        warn!(
            repo = %spec.full_name(),
            pr = number,
            branch = %branch,
            error = %error_chain(&err),
            "cannot delete temporary dispatch branch"
        );
    }
}

pub async fn handle_comment(state: Arc<AppState>, payload: Value) -> Result<()> {
    if payload.get("action").and_then(Value::as_str) != Some("created") {
        return Ok(());
    }
    if payload.pointer("/issue/pull_request").is_none() {
        return Ok(());
    }
    let Some(repo_id) = payload.pointer("/repository/id").and_then(Value::as_u64) else {
        return Ok(());
    };
    let Some(number) = payload.pointer("/issue/number").and_then(Value::as_u64) else {
        return Ok(());
    };
    let Some(body) = payload.pointer("/comment/body").and_then(Value::as_str) else {
        return Ok(());
    };
    let Some(login) = payload
        .pointer("/comment/user/login")
        .and_then(Value::as_str)
    else {
        return Ok(());
    };
    let user_id = payload
        .pointer("/comment/user/id")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let spec = {
        let repos = state.repos.read().await;
        repos.iter().find(|repo| repo.repo_id == repo_id).cloned()
    };
    let Some(spec) = spec else {
        return Ok(());
    };
    let config = config_for_pr(&state, &spec, number, None)
        .await
        .with_context(|| format!("load config for {} PR #{number}", spec.full_name()))?;

    // A command may arrive before the first reconcile has tracked the PR.
    if state
        .storage
        .get_pr(spec.repo_id, number)
        .with_context(|| format!("load PR #{number} for {}", spec.full_name()))?
        .is_none()
    {
        let _guard = state.lock.lock().await;
        if let Err(err) = reconcile_repo(&state, &spec).await {
            warn!(repo = %spec.full_name(), pr = number, error = %error_chain(&err), "pre-command reconcile failed");
        }
    }

    if login.eq_ignore_ascii_case(&state.bot_login) {
        return Ok(());
    }

    match commands::parse(&config.commands.prefix, body) {
        Parsed::NotAddressed => Ok(()),
        Parsed::Help => {
            state
                .github
                .comment(
                    spec.installation_id,
                    &spec.owner,
                    &spec.name,
                    number,
                    &format!("anastome: {}", commands::HELP),
                )
                .await?;
            Ok(())
        }
        Parsed::Unknown => {
            state
                .github
                .comment(
                    spec.installation_id,
                    &spec.owner,
                    &spec.name,
                    number,
                    &format!("anastome: unknown command. {}", commands::HELP),
                )
                .await?;
            Ok(())
        }
        Parsed::Command(command) => {
            let result = run_command(
                state.clone(),
                &spec,
                &config,
                number,
                login,
                user_id,
                command,
            )
            .await;
            if let Err(err) = &result {
                comment_best_effort(
                    &state,
                    &spec,
                    number,
                    &format!("anastome: command failed: {}", error_chain(err)),
                )
                .await;
            }
            result
        }
    }
}

async fn run_command(
    state: Arc<AppState>,
    spec: &RepoSpec,
    config: &RepoConfig,
    number: u64,
    login: &str,
    user_id: u64,
    command: Command,
) -> Result<()> {
    let pull = state
        .github
        .pull(spec.installation_id, &spec.owner, &spec.name, number)
        .await?;
    let is_author = pull.user.login.eq_ignore_ascii_case(login);

    let full_name = spec.full_name();
    let same_repo = pull
        .head
        .repo
        .as_ref()
        .is_some_and(|repo| repo.full_name.eq_ignore_ascii_case(&full_name));
    let fork_managed = !same_repo && pull.head.repo.is_some() && pull.maintainer_can_modify;
    let manages_base = pull.base.r#ref.as_deref() == Some(config.base.as_str());

    // `status` is informational, so it works on any PR, including closed,
    // draft, fork, and wrong-base ones; those are exactly the cases where the
    // report is useful. The queue-changing commands need a live PR that this
    // repository's configuration manages.
    if !matches!(command, Command::Status) {
        if pull.merged || !pull.state.eq_ignore_ascii_case("open") {
            comment_best_effort(
                &state,
                spec,
                number,
                "anastome: this PR is already merged or closed.",
            )
            .await;
            return Ok(());
        }
        if !same_repo && !fork_managed {
            let reason = if pull.head.repo.is_none() {
                "anastome: the fork repository for this PR was deleted."
            } else {
                "anastome: fork PRs need the author to enable `Allow edits from maintainers` \
                 before anastome can rebase the branch."
            };
            state
                .github
                .comment(
                    spec.installation_id,
                    &spec.owner,
                    &spec.name,
                    number,
                    reason,
                )
                .await?;
            return Ok(());
        }
        if !manages_base {
            let hint = if matches!(command, Command::Depend { .. }) {
                " Retarget the PR to that branch first."
            } else {
                ""
            };
            state
                .github
                .comment(
                    spec.installation_id,
                    &spec.owner,
                    &spec.name,
                    number,
                    &format!("anastome: this bot only manages `{}`.{hint}", config.base),
                )
                .await?;
            return Ok(());
        }
    }

    let role: Option<Role> = match state
        .github
        .permission(spec.installation_id, &spec.owner, &spec.name, login)
        .await
    {
        Ok(role) => role,
        // 404 means the user has no access at all; that is a normal answer.
        Err(err) if error_status(&err) == Some(404) => None,
        Err(err) => {
            warn!(
                repo = %spec.full_name(),
                pr = number,
                user = login,
                error = %error_chain(&err),
                "permission lookup failed"
            );
            // Fail closed, but do not claim the user lacks access when the
            // lookup itself failed.
            comment_best_effort(
                &state,
                spec,
                number,
                &format!(
                    "anastome: couldn't verify your permission with GitHub ({}); \
                     try again later. No command was run.",
                    error_chain(&err)
                ),
            )
            .await;
            return Ok(());
        }
    };

    let has_role = |roles: &[Role]| role.is_some_and(|role| config.role_allowed(roles, role));

    match command {
        Command::Enqueue => {
            if !has_role(&config.commands.enqueue_roles) {
                state
                    .github
                    .comment(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        number,
                        "anastome: you need write access to enqueue.",
                    )
                    .await?;
                return Ok(());
            }
            if pull.draft {
                state
                    .github
                    .comment(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        number,
                        "anastome: mark the PR ready for review first.",
                    )
                    .await?;
                return Ok(());
            }
            if state.storage.active(spec.repo_id, &config.base)? == Some(number) {
                post_status(
                    &state,
                    spec,
                    number,
                    "anastome: this PR is already being processed.",
                )
                .await?;
                return Ok(());
            }
            let token = state.github.token(spec.installation_id).await?;
            let mirror = state
                .git
                .ensure_mirror(&spec.owner, &spec.name, &token)
                .await
                .with_context(|| format!("prepare mirror for {}", spec.full_name()))?;
            state
                .git
                .fetch(&mirror, &token)
                .await
                .with_context(|| format!("fetch {}", spec.full_name()))?;
            ensure_fork_head_fetched(&state, spec, &mirror, &token, &pull).await?;
            let base_oid = state
                .git
                .remote_tip(&mirror, &config.base)
                .await
                .with_context(|| format!("resolve {}/{}", spec.full_name(), config.base))?;
            let patch = state
                .git
                .patch_id(&mirror, &base_oid, &pull.head.sha)
                .await
                .with_context(|| format!("compute patch-id for PR #{number}"))?;
            state.storage.put_head(
                spec.repo_id,
                number,
                &HeadRecord {
                    repo_full_name: pull.head.repo.as_ref().map(|repo| repo.full_name.clone()),
                    maintainer_can_modify: pull.maintainer_can_modify,
                },
            )?;
            state.storage.set_head(
                spec.repo_id,
                number,
                &pull.head.r#ref.clone().unwrap_or_default(),
                &pull.head.sha,
                &patch,
                now(),
            )?;
            state
                .storage
                .enqueue(spec.repo_id, number, Some((login, user_id)), &patch, now())?;
            post_status(&state, spec, number, "anastome: queued.").await?;
            Ok(())
        }
        Command::Run { rebase } => {
            if !(has_role(&config.commands.run_roles) || is_author) {
                state
                    .github
                    .comment(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        number,
                        "anastome: only the PR author or a writer may run CI.",
                    )
                    .await?;
                return Ok(());
            }
            if state.storage.active(spec.repo_id, &config.base)? == Some(number) {
                post_status(
                    &state,
                    spec,
                    number,
                    "anastome: this PR is already being processed.",
                )
                .await?;
                return Ok(());
            }
            if let Some(tracked) = state.storage.get_pr(spec.repo_id, number)?
                && let Some(at) = tracked.last_run_at
            {
                let cooldown = config.commands.run_cooldown.as_secs() as i64;
                let left = cooldown - (now() - at);
                if left > 0 {
                    post_status(
                        &state,
                        spec,
                        number,
                        &format!("anastome: run cooldown, try again in {left}s."),
                    )
                    .await?;
                    return Ok(());
                }
            }
            let token = state.github.token(spec.installation_id).await?;
            let mirror = state
                .git
                .ensure_mirror(&spec.owner, &spec.name, &token)
                .await
                .with_context(|| format!("prepare mirror for {}", spec.full_name()))?;
            state
                .git
                .fetch(&mirror, &token)
                .await
                .with_context(|| format!("fetch {}", spec.full_name()))?;
            ensure_fork_head_fetched(&state, spec, &mirror, &token, &pull).await?;
            let is_fork = pull_is_fork(spec, &pull);
            let head_repo = pull.head.repo.as_ref().map(|repo| repo.full_name.as_str());
            let mut head = pull.head.sha.clone();
            if rebase {
                let base_oid = state
                    .git
                    .remote_tip(&mirror, &config.base)
                    .await
                    .with_context(|| format!("resolve {}/{}", spec.full_name(), config.base))?;
                match state
                    .git
                    .rebase_onto(&mirror, &head, &base_oid, &config.committer)
                    .await
                    .with_context(|| format!("rebase PR #{number} onto {base_oid}"))?
                {
                    RebaseOutcome::UpToDate => {}
                    RebaseOutcome::Rewritten(sha) => {
                        let branch = pull.head.r#ref.clone().unwrap_or_default();
                        push_head_branch(
                            &state, spec, head_repo, &token, &mirror, &branch, &head, &sha,
                        )
                        .await
                        .with_context(|| format!("push rebased PR #{number} to `{branch}`"))?;
                        head = sha;
                    }
                    RebaseOutcome::Conflict => {
                        state
                            .github
                            .comment(
                                spec.installation_id,
                                &spec.owner,
                                &spec.name,
                                number,
                                "anastome: rebase conflict; nothing dispatched.",
                            )
                            .await?;
                        return Ok(());
                    }
                    RebaseOutcome::Empty => {
                        state
                            .github
                            .comment(
                                spec.installation_id,
                                &spec.owner,
                                &spec.name,
                                number,
                                "anastome: PR has no commits.",
                            )
                            .await?;
                        return Ok(());
                    }
                }
            }
            let mut run_id = None;
            let reference = if is_fork {
                let branch = fork_dispatch_branch(number, &head);
                state
                    .git
                    .push_branch_force(&mirror, &token, &branch, &head)
                    .await
                    .with_context(|| format!("create dispatch branch `{branch}`"))?;
                branch
            } else {
                pull.head.r#ref.clone().unwrap_or_default()
            };
            let workflows: Vec<&WorkflowConfig> = config.ci.workflows.iter().collect();
            let (declared_inputs, input_needs) =
                inspect_workflow_inputs(&state, spec, &mirror, &head, &workflows).await;
            let head_ref = pull.head.r#ref.clone().unwrap_or_default();
            let ctx = build_dispatch_context(
                &state,
                spec,
                &mirror,
                number,
                &pull.user.login,
                &head_ref,
                &head,
                Some(&pull.title),
                input_needs,
            )
            .await?;
            for (workflow, declared) in config.ci.workflows.iter().zip(&declared_inputs) {
                let inputs = ctx.inputs_for(declared.iter().map(String::as_str));
                match state
                    .github
                    .dispatch(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        &workflow.file,
                        &reference,
                        &inputs,
                    )
                    .await
                {
                    Ok(id) => run_id = id.or(run_id),
                    Err(err) => {
                        warn!(
                            repo = %spec.full_name(),
                            pr = number,
                            workflow = %workflow.file,
                            error = %error_chain(&err),
                            "cannot dispatch user run"
                        );
                        if is_fork {
                            cleanup_dispatch_branch(&state, spec, number, &head).await;
                        }
                        comment_best_effort(
                            &state,
                            spec,
                            number,
                            &format!(
                                "anastome: cannot dispatch `{}`: {}",
                                workflow.file,
                                dispatch_failure(&err)
                            ),
                        )
                        .await;
                        return Ok(());
                    }
                }
            }
            state
                .storage
                .set_last_run(spec.repo_id, number, run_id.unwrap_or(0), now())?;
            let message = match run_id {
                Some(id) => {
                    format!("anastome: dispatched run {id} on {head}; I'll report the checks.")
                }
                None => format!("anastome: dispatched CI on {head}; I'll report the checks."),
            };
            let dispatch_comment = post_status(&state, spec, number, &message).await?;
            state.storage.set_watch(
                spec.repo_id,
                number,
                &WatchRecord {
                    head_sha: head.clone(),
                    requested_at: now(),
                    dispatch_comment_id: Some(dispatch_comment),
                },
            )?;
            Ok(())
        }
        Command::Depend { on } => {
            // Serialise with a reconcile tick: otherwise an attempt could
            // start between the active check and writing the edge.
            let _guard = state.lock.lock().await;
            if !(has_role(&config.commands.enqueue_roles) || is_author) {
                state
                    .github
                    .comment(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        number,
                        "anastome: only the PR author or a writer may set dependencies.",
                    )
                    .await?;
                return Ok(());
            }
            if state
                .storage
                .get_pr(spec.repo_id, number)?
                .is_some_and(|pr| pr.is_active().unwrap_or(false))
            {
                state
                    .github
                    .comment(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        number,
                        "anastome: cannot change dependencies while an attempt is active.",
                    )
                    .await?;
                return Ok(());
            }

            let Some(on) = on else {
                state.storage.clear_dependency(spec.repo_id, number)?;
                state
                    .github
                    .comment(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        number,
                        "anastome: dependency cleared.",
                    )
                    .await?;
                return Ok(());
            };

            if on == number {
                state
                    .github
                    .comment(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        number,
                        "anastome: a PR cannot depend on itself.",
                    )
                    .await?;
                return Ok(());
            }

            let dependency = state
                .github
                .pull(spec.installation_id, &spec.owner, &spec.name, on)
                .await
                .with_context(|| format!("load dependency #{on} for PR #{number}"))?;

            if dependency.merged {
                state
                    .github
                    .comment(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        number,
                        &format!("anastome: #{on} is already merged; no dependency recorded."),
                    )
                    .await?;
                return Ok(());
            }
            if !dependency.state.eq_ignore_ascii_case("open") {
                state
                    .github
                    .comment(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        number,
                        &format!("anastome: #{on} is not open; no dependency recorded."),
                    )
                    .await?;
                return Ok(());
            }
            let dep_same_repo = dependency
                .head
                .repo
                .as_ref()
                .is_some_and(|repo| repo.full_name.eq_ignore_ascii_case(&full_name));
            let dep_fork_managed = !dep_same_repo
                && dependency.head.repo.is_some()
                && dependency.maintainer_can_modify;
            if !dep_same_repo && !dep_fork_managed {
                state
                    .github
                    .comment(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        number,
                        &format!(
                            "anastome: #{on} is a fork PR without maintainer edits; it cannot be a dependency."
                        ),
                    )
                    .await?;
                return Ok(());
            }
            if dependency.base.r#ref.as_deref() != Some(config.base.as_str()) {
                let found = dependency.base.r#ref.as_deref().unwrap_or("(unknown)");
                state
                    .github
                    .comment(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        number,
                        &format!(
                            "anastome: #{on} targets `{found}`, not `{}`; \
                             dependencies must land on the same base.",
                            config.base
                        ),
                    )
                    .await?;
                return Ok(());
            }
            if state.storage.dependency_reaches(spec.repo_id, on, number)? {
                state
                    .github
                    .comment(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        number,
                        &format!(
                            "anastome: #{number} depending on #{on} would create a dependency cycle."
                        ),
                    )
                    .await?;
                return Ok(());
            }

            let previous = state
                .storage
                .get_dependency(spec.repo_id, number)?
                .map(|dependency| dependency.on);
            state.storage.set_dependency(
                spec.repo_id,
                number,
                &DependencyRecord {
                    on,
                    requested_by: login.to_owned(),
                    requested_by_id: user_id,
                    created_at: now(),
                },
            )?;

            let queued = state
                .storage
                .get_pr(spec.repo_id, number)?
                .is_some_and(|pr| pr.state == State::Queued.as_u8());
            let mut body = if previous == Some(on) {
                format!("anastome: #{number} already depends on #{on}.")
            } else {
                format!("anastome: #{number} now depends on #{on}.")
            };
            body.push_str(&format!(" It will not be attempted until #{on} is merged."));
            if !queued {
                body.push_str(&format!(
                    " It is not queued; comment `{} enqueue` when it should land.",
                    config.commands.prefix
                ));
            }
            state
                .github
                .comment(spec.installation_id, &spec.owner, &spec.name, number, &body)
                .await?;
            Ok(())
        }
        Command::Status => {
            if role.is_none() && !is_author {
                state
                    .github
                    .comment(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        number,
                        "anastome: you need read access to view the status.",
                    )
                    .await?;
                return Ok(());
            }
            let Some(record) = state.storage.get_pr(spec.repo_id, number)? else {
                state
                    .github
                    .comment(
                        spec.installation_id,
                        &spec.owner,
                        &spec.name,
                        number,
                        "anastome: this PR is not tracked yet; try again after the next reconcile.",
                    )
                    .await?;
                return Ok(());
            };
            let watch = state.storage.get_watch(spec.repo_id, number)?;
            let dependency = state.storage.get_dependency(spec.repo_id, number)?;
            let active = state.storage.active(spec.repo_id, &config.base)?;
            let waiting = queue_depth(&state, spec, &config.base)?;
            let ahead = state
                .storage
                .queued_ahead(spec.repo_id, &config.base, number)?;
            let body = format_status(
                spec,
                config,
                &pull,
                &record,
                watch.as_ref(),
                dependency.as_ref(),
                active,
                ahead,
                waiting,
            )?;
            state
                .github
                .comment(spec.installation_id, &spec.owner, &spec.name, number, &body)
                .await?;
            Ok(())
        }
    }
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn human_age(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds < 5 {
        "just now".to_owned()
    } else if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 3600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h ago", seconds / 3600)
    } else {
        format!("{}d ago", seconds / 86_400)
    }
}

/// Collapse whitespace so a stored error that spans lines stays readable in a
/// single markdown bullet.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[allow(clippy::too_many_arguments)]
fn format_status(
    spec: &RepoSpec,
    config: &RepoConfig,
    pull: &PullRequest,
    pr: &PrRecord,
    watch: Option<&WatchRecord>,
    dependency: Option<&DependencyRecord>,
    active: Option<u64>,
    ahead: Option<usize>,
    waiting: usize,
) -> Result<String> {
    let state = pr.state()?;
    let in_progress = active.is_some_and(|number| number != pull.number);
    let position = ahead.map(|ahead| {
        (
            ahead + usize::from(in_progress) + 1,
            waiting + usize::from(in_progress),
        )
    });

    // GitHub's view wins over a record that has not been reconciled yet.
    let mut body = if pull.merged {
        match pull.merge_commit_sha.as_deref() {
            Some(sha) => format!("anastome: **merged** as `{}`", short_sha(sha)),
            None => "anastome: **merged**".to_owned(),
        }
    } else if !pull.state.eq_ignore_ascii_case("open") {
        format!(
            "anastome: **{}** — this PR is not open",
            pull.state.to_ascii_lowercase()
        )
    } else {
        match state {
            State::Candidate => "anastome: **candidate** — not queued".to_owned(),
            State::Queued => match position {
                Some((position, total)) => format!(
                    "anastome: **queued** — position {position} of {total} on `{}`",
                    config.base
                ),
                None => format!("anastome: **queued** on `{}`", config.base),
            },
            State::Rebasing => format!(
                "anastome: **rebasing** — preparing `{}` on `{}`",
                pr.tested_sha
                    .as_deref()
                    .map(short_sha)
                    .unwrap_or("the head"),
                config.base
            ),
            State::Dispatching => "anastome: **dispatching** — CI dispatch in progress".to_owned(),
            State::Testing => "anastome: **testing**".to_owned(),
            State::Merging => "anastome: **merging** — checks passed".to_owned(),
            State::Failed => "anastome: **failed**".to_owned(),
            State::Merged => "anastome: **merged**".to_owned(),
            State::Excluded => "anastome: **excluded**".to_owned(),
        }
    };

    let mut details = Vec::new();
    if pr.head_ref.is_empty() {
        details.push(format!("- Head `{}`", short_sha(&pr.head_sha)));
    } else {
        details.push(format!(
            "- Head `{}` (branch `{}`)",
            short_sha(&pr.head_sha),
            pr.head_ref
        ));
    }

    let show_tested = state.is_active() || matches!(state, State::Failed | State::Merged);
    if show_tested && let Some(tested) = pr.tested_sha.as_deref() {
        match pr.base_oid.as_deref() {
            Some(base) => details.push(format!(
                "- Tested head `{}` (base `{}`)",
                short_sha(tested),
                short_sha(base)
            )),
            None => details.push(format!("- Tested head `{}`", short_sha(tested))),
        }
    }

    if let Some(run_id) = pr.run_id {
        details.push(format!(
            "- Run [#{run_id}]({})",
            actions_run_url(spec, run_id)
        ));
    }

    let queued_or_active = matches!(
        state,
        State::Queued | State::Rebasing | State::Dispatching | State::Testing | State::Merging
    );
    if pr.enqueued_at > 0 && (queued_or_active || pr.enqueued_by.is_some()) {
        let by = match pr.enqueued_by.as_deref() {
            Some(login) => format!("by @{login}"),
            None => "automatically".to_owned(),
        };
        details.push(format!(
            "- Enqueued {by} · {}",
            human_age(now() - pr.enqueued_at)
        ));
    }

    if state.is_active() && pr.generation > 0 {
        details.push(format!("- Attempt {}", pr.generation));
    }

    if !pull.merged
        && state != State::Merged
        && let Some(error) = pr.last_error.as_deref()
        && !error.is_empty()
    {
        details.push(format!("- Last error: {}", one_line(error)));
    }

    if let Some(watch) = watch {
        details.push(format!(
            "- User run in progress on `{}` · requested {}",
            short_sha(&watch.head_sha),
            human_age(now() - watch.requested_at)
        ));
    }

    if let Some(dependency) = dependency {
        details.push(format!(
            "- Depends on #{}; it must be merged first.",
            dependency.on
        ));
    }

    if !pull.merged && pull.state.eq_ignore_ascii_case("open") {
        match state {
            State::Candidate => {
                if pull.draft {
                    details.push(
                        "- PR is a draft; mark it ready for review to make it eligible.".to_owned(),
                    );
                } else if pull.base.r#ref.as_deref() != Some(config.base.as_str()) {
                    let found = pull.base.r#ref.as_deref().unwrap_or("(unknown)");
                    details.push(format!(
                        "- This bot manages `{}`; the PR targets `{found}`.",
                        config.base
                    ));
                } else if pull
                    .head
                    .repo
                    .as_ref()
                    .is_none_or(|repo| !repo.full_name.eq_ignore_ascii_case(&spec.full_name()))
                    && !pull.maintainer_can_modify
                {
                    details.push(
                        "- Fork PR: the author must enable `Allow edits from maintainers`."
                            .to_owned(),
                    );
                } else if let Some(label) = config.excluded_by(&pull.labels()) {
                    details.push(format!("- Excluded by label `{label}`."));
                } else if config.is_auto_author(&pull.user.login) {
                    if waiting >= config.limits.max_queue {
                        details.push(format!(
                            "- The queue is full ({waiting}/{}); it will enter when space frees.",
                            config.limits.max_queue
                        ));
                    } else {
                        details.push("- Waiting to be enqueued automatically.".to_owned());
                    }
                } else {
                    details.push(format!(
                        "- Comment `{} enqueue` to queue it.",
                        config.commands.prefix
                    ));
                }
            }
            State::Excluded => {
                if let Some(label) = config.excluded_by(&pull.labels()) {
                    details.push(format!("- Excluded by label `{label}`."));
                } else {
                    details.push("- Excluded by a configured label.".to_owned());
                }
                details.push(format!(
                    "- Remove the label and comment `{} enqueue` to re-evaluate.",
                    config.commands.prefix
                ));
            }
            State::Failed => {
                details.push(format!(
                    "- Comment `{} enqueue` to retry.",
                    config.commands.prefix
                ));
            }
            _ => {}
        }
    }

    if !details.is_empty() {
        body.push_str("\n\n");
        body.push_str(&details.join("\n"));
    }
    body.push_str(&format!(
        "\n\nUpdated {}.",
        human_age(now() - pr.updated_at)
    ));
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_backs_off_and_honours_rate_limit_reset() {
        let mut discovery = Discovery::default();
        assert!(discovery.due(Instant::now()));

        discovery.schedule(DISCOVERY_REFRESH);
        assert!(!discovery.due(Instant::now()));
        assert!(discovery.due(Instant::now() + DISCOVERY_REFRESH));

        // A reset in the past still waits the safety margin.
        discovery.schedule_reset(Some(0));
        assert!(!discovery.due(Instant::now()));
        assert!(discovery.due(Instant::now() + RATE_LIMIT_MARGIN + Duration::from_secs(1)));

        // A throttle without a reset header uses the fallback cooldown.
        discovery.schedule_reset(None);
        assert!(!discovery.due(Instant::now()));
        assert!(discovery.due(Instant::now() + RATE_LIMIT_FALLBACK + Duration::from_secs(1)));
    }

    #[test]
    fn cached_config_expires() {
        let config = RepoConfig::parse(include_str!("../examples/config.example.yml")).unwrap();
        let now = Instant::now();
        let cached = CachedConfig {
            config,
            fetched_at: now,
        };
        assert!(cached.fresh(now));
        assert!(!cached.fresh(now + CONFIG_REFRESH));
    }

    #[test]
    fn webhook_payload_yields_associated_pull_requests() {
        let payload = serde_json::json!({
            "check_run": { "pull_requests": [{ "number": 7 }, { "number": 3 }] },
            "workflow_run": { "pull_requests": [{ "number": 7 }] },
        });
        assert_eq!(payload_pull_requests(&payload), vec![3, 7]);

        let payload = serde_json::json!({
            "issue": { "number": 9, "pull_request": { "url": "..." } },
        });
        assert_eq!(payload_pull_requests(&payload), vec![9]);

        // A plain issue comment is not a PR and must not be commented on.
        let payload = serde_json::json!({ "issue": { "number": 9 } });
        assert!(payload_pull_requests(&payload).is_empty());
    }

    #[test]
    fn config_error_body_shows_detail_and_fix_hint() {
        let body = config_error_body("invalid type: string");
        assert!(body.contains("`.github/anastome.yml`"));
        assert!(body.contains("invalid type: string"));
        assert!(body.contains("examples/config.example.yml"));
    }

    #[test]
    fn invalid_config_is_fallback_eligible() {
        let err = anyhow::Error::new(InvalidConfig::new("bad schema"));
        assert!(config_fallback_eligible(&err));
        let err = anyhow::anyhow!("network failure");
        assert!(!config_fallback_eligible(&err));
    }

    #[test]
    fn reconcile_requests_coalesce() {
        let request = ReconcileRequest::default();

        // A burst collapses into one pass.
        request.request();
        request.request();
        assert!(request.take());
        assert!(!request.take());

        // An event that arrives during a pass leaves exactly one more pending.
        request.request();
        assert!(request.take());
        assert!(!request.take());
    }

    #[test]
    fn active_pr_is_not_re_enqueued_on_a_changed_patch() {
        for state in [
            State::Rebasing,
            State::Dispatching,
            State::Testing,
            State::Merging,
        ] {
            assert!(!auto_enqueue_on_patch_change(state, true));
        }
        assert!(auto_enqueue_on_patch_change(State::Queued, false));
        assert!(auto_enqueue_on_patch_change(State::Candidate, true));
        assert!(!auto_enqueue_on_patch_change(State::Candidate, false));
        assert!(auto_enqueue_on_patch_change(State::Failed, true));
    }

    fn check(name: &str, status: &str, conclusion: Option<&str>) -> CheckRun {
        CheckRun {
            name: name.into(),
            status: status.into(),
            conclusion: conclusion.map(str::to_owned),
            head_sha: "a".repeat(40),
            html_url: None,
            details_url: None,
            completed_at: None,
            app: None,
        }
    }

    #[test]
    fn formats_check_summary() {
        let required = vec!["a".to_string(), "b".to_string()];
        let checks = vec![
            CheckRun {
                html_url: Some("https://example.test/a".into()),
                ..check("a", "completed", Some("success"))
            },
            check("b", "completed", Some("success")),
        ];
        let summary = format_check_summary(&checks, &required).unwrap();
        assert!(summary.contains("`a`: success — https://example.test/a"));
        assert!(summary.contains("`b`: success"));
        assert!(summary.contains("Checks:"));
    }

    #[test]
    fn ignores_own_check_runs() {
        use crate::github::CheckApp;

        let own = |mut check: CheckRun| {
            check.app = Some(CheckApp {
                slug: "anastome".into(),
            });
            check
        };
        let mut real = check("Nix Build", "in_progress", None);
        real.app = Some(CheckApp {
            slug: "github-actions".into(),
        });
        let external = external_checks(
            "anastome",
            &[
                own(check("anastome", "in_progress", None)),
                own(check("Nix Build", "completed", Some("success"))),
                real,
            ],
        );
        assert_eq!(external.len(), 1);
        assert_eq!(external[0].status, "in_progress");
    }

    #[test]
    fn maps_check_conclusions_to_status_states() {
        assert_eq!(status_state(&check("a", "in_progress", None)), "pending");
        assert_eq!(
            status_state(&check("a", "completed", Some("success"))),
            "success"
        );
        assert_eq!(
            status_state(&check("a", "completed", Some("skipped"))),
            "success"
        );
        assert_eq!(
            status_state(&check("a", "completed", Some("failure"))),
            "failure"
        );
        assert_eq!(
            status_state(&check("a", "completed", Some("cancelled"))),
            "error"
        );
        assert_eq!(status_state(&check("a", "completed", None)), "failure");
    }

    #[test]
    fn mirror_prefers_origin_details_url() {
        let mut check = check("a", "in_progress", None);
        check.html_url = Some("https://github.com/check".into());
        check.details_url = Some("https://ci.example/job".into());
        assert_eq!(origin_details_url(&check), Some("https://ci.example/job"));

        check.details_url = None;
        assert_eq!(origin_details_url(&check), Some("https://github.com/check"));
    }

    #[test]
    fn prefers_the_running_check_over_a_stale_completion() {
        let stale = CheckRun {
            completed_at: Some("2026-01-01T00:00:00Z".into()),
            ..check("a", "completed", Some("failure"))
        };
        let running = check("a", "in_progress", None);
        assert!(prefer_check(&stale, &running));
        assert!(!prefer_check(&running, &stale));

        let older = CheckRun {
            completed_at: Some("2025-01-01T00:00:00Z".into()),
            ..check("a", "completed", Some("failure"))
        };
        let newer = CheckRun {
            completed_at: Some("2026-01-01T00:00:00Z".into()),
            ..check("a", "completed", Some("success"))
        };
        assert!(prefer_check(&older, &newer));
        assert!(!prefer_check(&newer, &older));
    }

    #[test]
    fn required_checks_must_all_be_green() {
        let required = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            required_outcome(&[check("a", "completed", Some("success"))], &required),
            CheckOutcome::Pending
        );
        assert_eq!(
            required_outcome(
                &[
                    check("a", "completed", Some("success")),
                    check("b", "in_progress", None)
                ],
                &required
            ),
            CheckOutcome::Pending
        );
        assert_eq!(
            required_outcome(
                &[
                    check("a", "completed", Some("success")),
                    check("b", "completed", Some("failure"))
                ],
                &required
            ),
            CheckOutcome::Failed("b".into())
        );
        assert_eq!(
            required_outcome(
                &[
                    check("a", "completed", Some("success")),
                    check("b", "completed", Some("skipped"))
                ],
                &required
            ),
            CheckOutcome::Success
        );
    }

    use crate::github::{BranchRef, Label, RepoRef, User};

    fn test_config() -> RepoConfig {
        RepoConfig::parse(include_str!("../examples/config.example.yml")).unwrap()
    }

    fn test_spec() -> RepoSpec {
        RepoSpec {
            repo_id: 1,
            owner: "owner".into(),
            name: "repo".into(),
            installation_id: 1,
            default_branch: "main".into(),
        }
    }

    fn test_pull() -> PullRequest {
        let repo = Some(RepoRef {
            full_name: "owner/repo".into(),
        });
        PullRequest {
            number: 7,
            title: "Test PR".into(),
            user: User {
                login: "alice".into(),
                id: 2,
            },
            base: BranchRef {
                sha: "b".repeat(40),
                r#ref: Some("main".into()),
                repo: repo.clone(),
            },
            head: BranchRef {
                sha: "a".repeat(40),
                r#ref: Some("feature".into()),
                repo,
            },
            draft: false,
            state: "open".into(),
            labels: Vec::new(),
            mergeable: None,
            merged: false,
            merge_commit_sha: None,
            maintainer_can_modify: false,
        }
    }

    fn test_pr(state: State) -> PrRecord {
        PrRecord {
            author: "alice".into(),
            author_id: 2,
            base: "main".into(),
            head_ref: "feature".into(),
            head_sha: "a".repeat(40),
            state: state.as_u8(),
            base_oid: None,
            tested_sha: None,
            check_run_id: None,
            check_run_sha: None,
            run_id: None,
            patch_id: "patch".into(),
            enqueued_by: None,
            enqueued_by_id: None,
            enqueued_patch_id: None,
            attempts: 0,
            generation: 0,
            enqueued_at: 0,
            comment_id: None,
            last_run_at: None,
            last_run_id: None,
            last_error: None,
            updated_at: now(),
        }
    }

    fn render(
        pr: &PrRecord,
        pull: &PullRequest,
        watch: Option<&WatchRecord>,
        active: Option<u64>,
        ahead: Option<usize>,
        waiting: usize,
    ) -> String {
        format_status(
            &test_spec(),
            &test_config(),
            pull,
            pr,
            watch,
            None,
            active,
            ahead,
            waiting,
        )
        .unwrap()
    }

    #[test]
    fn status_queued_reports_position() {
        let mut pr = test_pr(State::Queued);
        pr.enqueued_at = now() - 120;
        let body = render(&pr, &test_pull(), None, Some(9), Some(1), 3);
        assert!(body.contains("**queued** — position 3 of 4"));
        assert!(body.contains("Enqueued automatically"));
    }

    #[test]
    fn status_testing_shows_run_and_attempt() {
        let mut pr = test_pr(State::Testing);
        pr.base_oid = Some("b".repeat(40));
        pr.tested_sha = Some("c".repeat(40));
        pr.run_id = Some(42);
        pr.generation = 2;
        pr.enqueued_by = Some("alice".into());
        pr.enqueued_at = now() - 60;
        let body = render(&pr, &test_pull(), None, Some(7), None, 0);
        assert!(body.contains("**testing**"));
        assert!(body.contains("Tested head `ccccccc`"));
        assert!(body.contains("Run [#42](https://github.com/owner/repo/actions/runs/42)"));
        assert!(body.contains("Attempt 2"));
        assert!(body.contains("Enqueued by @alice"));
    }

    #[test]
    fn status_candidate_explains_how_to_queue() {
        let body = render(
            &test_pr(State::Candidate),
            &test_pull(),
            None,
            None,
            None,
            0,
        );
        assert!(body.contains("**candidate** — not queued"));
        assert!(body.contains("Comment `@anastome enqueue` to queue it."));

        let mut draft = test_pull();
        draft.draft = true;
        let body = render(&test_pr(State::Candidate), &draft, None, None, None, 0);
        assert!(body.contains("PR is a draft"));
    }

    #[test]
    fn status_excluded_names_the_label() {
        let mut pull = test_pull();
        pull.labels = vec![Label { name: "WIP".into() }];
        let body = render(&test_pr(State::Excluded), &pull, None, None, None, 0);
        assert!(body.contains("Excluded by label `wip`"));
    }

    #[test]
    fn status_failed_offers_retry_and_a_watch() {
        let mut pr = test_pr(State::Failed);
        pr.tested_sha = Some("c".repeat(40));
        pr.last_error = Some("required check `Nix Build` failed\n\nhint".into());
        let watch = WatchRecord {
            head_sha: "d".repeat(40),
            requested_at: now() - 30,
            dispatch_comment_id: None,
        };
        let body = render(&pr, &test_pull(), Some(&watch), None, None, 0);
        assert!(body.contains("**failed**"));
        assert!(body.contains("Last error: required check `Nix Build` failed hint"));
        assert!(body.contains("Comment `@anastome enqueue` to retry."));
        assert!(body.contains("User run in progress on `ddddddd`"));
    }

    #[test]
    fn status_merged_uses_the_merge_commit() {
        let mut pull = test_pull();
        pull.merged = true;
        pull.state = "closed".into();
        pull.merge_commit_sha = Some("e".repeat(40));
        let mut pr = test_pr(State::Merged);
        pr.tested_sha = Some("c".repeat(40));
        let body = render(&pr, &pull, None, None, None, 0);
        assert!(body.contains("**merged** as `eeeeeee`"));
    }

    #[test]
    fn status_auto_author_waits_for_capacity() {
        let mut pull = test_pull();
        pull.user.login = "serephus".into();
        let body = render(&test_pr(State::Candidate), &pull, None, None, None, 20);
        assert!(body.contains("The queue is full (20/20)"));
    }

    #[test]
    fn status_names_dependency() {
        let dependency = DependencyRecord {
            on: 42,
            requested_by: "alice".into(),
            requested_by_id: 1,
            created_at: now(),
        };
        let body = format_status(
            &test_spec(),
            &test_config(),
            &test_pull(),
            &test_pr(State::Queued),
            None,
            Some(&dependency),
            None,
            None,
            0,
        )
        .unwrap();
        assert!(body.contains("Depends on #42; it must be merged first."));
    }

    #[test]
    fn labels_follow_the_state_machine() {
        let prefix = "anastome";
        assert!(desired_labels(State::Candidate, prefix).is_empty());
        assert!(desired_labels(State::Excluded, prefix).is_empty());
        for state in [State::Queued, State::Rebasing, State::Dispatching] {
            assert_eq!(desired_labels(state, prefix), vec!["anastome-queue"]);
        }
        for state in [State::Testing, State::Merging] {
            assert_eq!(
                desired_labels(state, prefix),
                vec!["anastome-queue", "anastome-checks"]
            );
        }
        assert_eq!(
            desired_labels(State::Failed, prefix),
            vec!["anastome-failed"]
        );
        assert_eq!(
            desired_labels(State::Merged, prefix),
            vec!["anastome-merged"]
        );
    }

    #[test]
    fn label_changes_leave_unmanaged_labels_alone() {
        let managed = managed_labels("anastome");
        let current = vec!["wip".to_string(), "Anastome-Queue".to_string()];
        let desired = vec!["anastome-queue".to_string(), "anastome-checks".to_string()];
        let (adds, removes) = label_changes(&current, &desired, &managed);
        assert_eq!(adds, vec!["anastome-checks"]);
        assert!(removes.is_empty());

        let (adds, removes) = label_changes(&current, &[], &managed);
        assert!(adds.is_empty());
        assert_eq!(removes, vec!["anastome-queue"]);
    }

    #[test]
    fn ages_are_human_readable() {
        assert_eq!(human_age(-5), "just now");
        assert_eq!(human_age(2), "just now");
        assert_eq!(human_age(30), "30s ago");
        assert_eq!(human_age(120), "2m ago");
        assert_eq!(human_age(7200), "2h ago");
        assert_eq!(human_age(172_800), "2d ago");
    }
}
