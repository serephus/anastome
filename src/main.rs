use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anastome::engine::{self, AppState};
use anastome::git::Git;
use anastome::github::Github;
use anastome::server;
use anastome::storage::Storage;
use anyhow::{Context, Result};
use clap::Parser;
use tokio::sync::RwLock;

/// GitHub allows redelivering failed webhooks for a few days; keep dedupe
/// entries comfortably longer than that.
const EVENT_RETENTION_SECONDS: i64 = 7 * 24 * 60 * 60;
const EVENT_PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Parser)]
#[command(version, about = "Semi-linear merge queue for GitHub")]
struct Args {
    #[arg(long, env = "DATABASE_PATH", default_value = "anastome.redb")]
    database: PathBuf,

    #[arg(long, env = "GIT_ROOT", default_value = "repos")]
    git_root: PathBuf,

    #[arg(long, env = "BIND", default_value = "127.0.0.1:8080")]
    bind: SocketAddr,

    /// Recreate the state database (allowed before 1.0).
    #[arg(long, env = "RESET_STATE", default_value_t = false)]
    reset_state: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "anastome=info".into()),
        )
        .init();

    let args = Args::parse();
    if args.reset_state {
        Storage::reset(&args.database)?;
        tracing::warn!("state database was reset");
    }

    let app_id: u64 = env("APP_ID").context("APP_ID")?.parse().context("APP_ID")?;
    let private_key = secret("APP_PRIVATE_KEY_FILE", "APP_PRIVATE_KEY")?;
    let webhook_secret = secret("WEBHOOK_SECRET_FILE", "WEBHOOK_SECRET")?;

    let github = Arc::new(Github::new(app_id, &private_key)?);
    let git = Arc::new(Git::new(&args.git_root)?);
    let storage = Arc::new(Storage::open(&args.database).context("open state database")?);
    prune_events(&storage);

    let state = Arc::new(AppState {
        storage,
        git,
        github,
        webhook_secret: Arc::new(webhook_secret.into_bytes()),
        bot_login: format!(
            "{}[bot]",
            std::env::var("APP_SLUG").unwrap_or_else(|_| "anastome".into())
        ),
        repos: RwLock::new(Vec::new()),
        configs: Default::default(),
        pr_configs: Default::default(),
        reconcile: Default::default(),
        labels_ready: Default::default(),
        discovery: Default::default(),
        config_notices: Default::default(),
        lock: Default::default(),
    });

    // Discover every repository the App is installed on. Installing the App is
    // the grant; `.github/anastome.yml` is the per-repo opt-in. Discovery is
    // expensive (one API call per installation), so the tick only retries it
    // after a backoff, and installation webhooks trigger it directly.
    engine::discover_repos(&state).await;

    // One worker owns every reconcile; webhooks and the tick only wake it.
    tokio::spawn(engine::run_reconciler(state.clone()));

    // A periodic tick repairs missed webhooks and advances in-flight attempts.
    let tick_state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(45));
        let mut last_prune = Instant::now();
        loop {
            interval.tick().await;
            if last_prune.elapsed() >= EVENT_PRUNE_INTERVAL {
                last_prune = Instant::now();
                prune_events(&tick_state.storage);
            }
            engine::maybe_discover_repos(&tick_state).await;
            tick_state.reconcile.request();
        }
    });

    // Log the configs that loaded; missing repositories are retried by discovery.
    {
        let specs = state.repos.read().await;
        for (id, cached) in state.configs.read().await.iter() {
            let name = specs
                .iter()
                .find(|spec| spec.repo_id == *id)
                .map(|spec| spec.full_name())
                .unwrap_or_else(|| id.to_string());
            tracing::info!(
                repo = %name,
                repo_id = id,
                base = %cached.config.base,
                "config loaded"
            );
        }
    }

    server::serve(state, args.bind).await
}

fn prune_events(storage: &Storage) {
    let cutoff = engine::now() - EVENT_RETENTION_SECONDS;
    match storage.prune_events(cutoff) {
        Ok(removed) if removed > 0 => tracing::info!(removed, "pruned old webhook deliveries"),
        Ok(_) => {}
        Err(err) => tracing::warn!(error = %err, "cannot prune old webhook deliveries"),
    }
}

fn env(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("{name} is not set"))
}

fn secret(file_var: &str, value_var: &str) -> Result<String> {
    let value = if let Ok(path) = std::env::var(file_var) {
        std::fs::read_to_string(&path).with_context(|| format!("read {file_var} from {path}"))?
    } else {
        env(value_var)?
    };
    // Editors add a trailing newline; GitHub's webhook secret does not have
    // one, and an extra byte would break the HMAC. PEMs tolerate this too.
    Ok(value.trim_end().to_owned())
}
