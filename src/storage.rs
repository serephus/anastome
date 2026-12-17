use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use redb::{Builder, Database, ReadableDatabase, ReadableTable, TableDefinition};
use redb_derive::{Key, Value};

const FORMAT_VERSION: u64 = 1;
/// redb defaults to a 1 GiB page cache, which is far more than this database
/// needs. Keep the steady-state footprint small on constrained hosts.
const PAGE_CACHE_SIZE: usize = 16 * 1024 * 1024;

const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
const REPOS: TableDefinition<u64, RepoRecord> = TableDefinition::new("repos");
const PRS: TableDefinition<PrKey, PrRecord> = TableDefinition::new("prs");
const ACTIVE: TableDefinition<BaseKey, u64> = TableDefinition::new("active");
const ATTEMPTS: TableDefinition<AttemptKey, AttemptRecord> = TableDefinition::new("attempts");
const EVENTS: TableDefinition<&str, EventRecord> = TableDefinition::new("events");
const WATCHES: TableDefinition<PrKey, WatchRecord> = TableDefinition::new("run_watches");
const COMMENTS: TableDefinition<PrKey, CommentIds> = TableDefinition::new("comments");
const MIRRORS: TableDefinition<MirrorKey, MirrorRecord> = TableDefinition::new("check_mirrors");
const DEPENDENCIES: TableDefinition<PrKey, DependencyRecord> = TableDefinition::new("dependencies");
const CONFIG_NOTICES: TableDefinition<PrKey, ConfigNoticeRecord> =
    TableDefinition::new("config_notices");
const HEADS: TableDefinition<PrKey, HeadRecord> = TableDefinition::new("heads");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum State {
    Candidate = 0,
    Queued = 1,
    Rebasing = 2,
    Dispatching = 3,
    Testing = 4,
    Merging = 5,
    Failed = 6,
    Merged = 7,
    Excluded = 8,
}

impl State {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(value: u8) -> Result<Self> {
        Ok(match value {
            0 => Self::Candidate,
            1 => Self::Queued,
            2 => Self::Rebasing,
            3 => Self::Dispatching,
            4 => Self::Testing,
            5 => Self::Merging,
            6 => Self::Failed,
            7 => Self::Merged,
            8 => Self::Excluded,
            other => bail!("unknown state {other}"),
        })
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Rebasing | Self::Dispatching | Self::Testing | Self::Merging
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Candidate => "candidate",
            Self::Queued => "queued",
            Self::Rebasing => "rebasing",
            Self::Dispatching => "dispatching",
            Self::Testing => "testing",
            Self::Merging => "merging",
            Self::Failed => "failed",
            Self::Merged => "merged",
            Self::Excluded => "excluded",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Key, Value)]
pub struct PrKey {
    pub repo_id: u64,
    pub number: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Key, Value)]
pub struct BaseKey {
    pub repo_id: u64,
    pub base: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Key, Value)]
pub struct AttemptKey {
    pub repo_id: u64,
    pub number: u64,
    pub generation: u64,
}

#[derive(Debug, Clone, Value)]
pub struct RepoRecord {
    pub installation_id: u64,
    pub owner: String,
    pub name: String,
    pub default_branch: String,
    pub activated_at: i64,
    pub config_sha: Option<String>,
    pub config_yaml: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Value)]
pub struct PrRecord {
    pub author: String,
    pub author_id: u64,
    pub base: String,
    pub head_ref: String,
    pub head_sha: String,
    pub state: u8,
    pub base_oid: Option<String>,
    pub tested_sha: Option<String>,
    pub check_run_id: Option<u64>,
    pub check_run_sha: Option<String>,
    pub run_id: Option<u64>,
    pub patch_id: String,
    pub enqueued_by: Option<String>,
    pub enqueued_by_id: Option<u64>,
    pub enqueued_patch_id: Option<String>,
    pub attempts: u32,
    pub generation: u64,
    pub enqueued_at: i64,
    pub comment_id: Option<u64>,
    pub last_run_at: Option<i64>,
    pub last_run_id: Option<u64>,
    pub last_error: Option<String>,
    pub updated_at: i64,
}

impl PrRecord {
    pub fn state(&self) -> Result<State> {
        State::from_u8(self.state)
    }

    pub fn is_active(&self) -> Result<bool> {
        Ok(self.state()?.is_active())
    }
}

#[derive(Debug, Clone, Value)]
pub struct AttemptRecord {
    pub head_before: String,
    pub head_after: String,
    pub base_oid: String,
    pub run_id: Option<u64>,
    pub conclusion: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

/// A commit status anastome publishes on the tested head so that a reported
/// check is visible in the pull request's checks section. GitHub hides job
/// checks produced by `workflow_dispatch` there.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Key, Value)]
pub struct MirrorKey {
    pub repo_id: u64,
    pub number: u64,
    pub name: String,
}

#[derive(Debug, Clone, Value)]
pub struct MirrorRecord {
    /// The id of the last status posted for this context.
    pub id: u64,
    pub sha: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub details_url: Option<String>,
}

#[derive(Debug, Clone, Value)]
pub struct EventRecord {
    pub repo_id: u64,
    pub kind: String,
    /// Legacy field kept for the on-disk record layout; new deliveries leave
    /// it empty because dedupe only needs the delivery id and timestamp.
    pub payload: Vec<u8>,
    pub received_at: i64,
}

/// A user-triggered `@anastome run` whose result has not been reported yet.
#[derive(Debug, Clone, Value)]
pub struct WatchRecord {
    pub head_sha: String,
    pub requested_at: i64,
    /// The "dispatched CI" comment, removed when the result is posted.
    pub dispatch_comment_id: Option<u64>,
}

/// Transient status comments (queued, dispatched, cooldown) that can be
/// removed once a final result is posted.
#[derive(Debug, Clone, Default, Value)]
pub struct CommentIds {
    pub ids: Vec<u64>,
}

/// A PR this PR must wait for. The edge is stored separately from `PrRecord`
/// so adding it does not change the on-disk record layout.
#[derive(Debug, Clone, Value)]
pub struct DependencyRecord {
    pub on: u64,
    pub requested_by: String,
    pub requested_by_id: u64,
    pub created_at: i64,
}

/// A configuration error already reported on a PR. Used to avoid repeating the
/// same comment for every webhook delivery while the file stays broken.
#[derive(Debug, Clone, Value)]
pub struct ConfigNoticeRecord {
    pub error: String,
    pub comment_id: Option<u64>,
    pub updated_at: i64,
}

/// Where a PR's head branch lives. Kept in its own table so adding fork
/// support does not change the on-disk `PrRecord` layout.
#[derive(Debug, Clone, Value)]
pub struct HeadRecord {
    /// Repository that owns the PR branch; `None` for a deleted fork.
    pub repo_full_name: Option<String>,
    /// Whether the fork author allowed maintainers to update the branch.
    pub maintainer_can_modify: bool,
}

pub struct Storage {
    db: Arc<Database>,
}

impl Storage {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create database directory {}", parent.display()))?;
        }
        let db = Builder::new()
            .set_cache_size(PAGE_CACHE_SIZE)
            .create(path)
            .with_context(|| format!("open redb database {}", path.display()))?;
        let storage = Self { db: Arc::new(db) };
        storage.ensure_format()?;
        Ok(storage)
    }

    /// Remove the state file. Used by `--reset-state` before 1.0.
    pub fn reset(path: impl AsRef<Path>) -> Result<()> {
        match std::fs::remove_file(path.as_ref()) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).context("remove redb file"),
        }
    }

    fn ensure_format(&self) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut meta = txn.open_table(META)?;
            let found = meta.get("format_version")?.map(|value| value.value());
            match found {
                Some(found) if found == FORMAT_VERSION => {}
                Some(found) => bail!(
                    "redb format version {} is not supported (expected {}); \
                     back up and restart with --reset-state",
                    found,
                    FORMAT_VERSION
                ),
                None => {
                    meta.insert("format_version", FORMAT_VERSION)?;
                }
            }
        }
        {
            // redb does not create tables on reads, and opening only META on a
            // fresh database made the first reconcile fail with "Table 'prs'
            // does not exist". Opening each table in a write transaction
            // creates it.
            txn.open_table(REPOS)?;
            txn.open_table(PRS)?;
            txn.open_table(ACTIVE)?;
            txn.open_table(ATTEMPTS)?;
            txn.open_table(EVENTS)?;
            txn.open_table(WATCHES)?;
            txn.open_table(COMMENTS)?;
            txn.open_table(MIRRORS)?;
            txn.open_table(DEPENDENCIES)?;
            txn.open_table(CONFIG_NOTICES)?;
            txn.open_table(HEADS)?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn put_repo(&self, id: u64, record: &RepoRecord) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut repos = txn.open_table(REPOS)?;
            repos.insert(id, record.clone())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get_repo(&self, id: u64) -> Result<Option<RepoRecord>> {
        let txn = self.db.begin_read()?;
        let repos = txn.open_table(REPOS)?;
        Ok(repos.get(id)?.map(|v| v.value()))
    }

    pub fn list_repos(&self) -> Result<Vec<(u64, RepoRecord)>> {
        let txn = self.db.begin_read()?;
        let repos = txn.open_table(REPOS)?;
        let mut out = Vec::new();
        for entry in repos.iter()? {
            let (id, record) = entry?;
            out.push((id.value(), record.value()));
        }
        Ok(out)
    }

    pub fn get_pr(&self, repo_id: u64, number: u64) -> Result<Option<PrRecord>> {
        let txn = self.db.begin_read()?;
        let prs = txn.open_table(PRS)?;
        let key = PrKey { repo_id, number };
        Ok(prs.get(&key)?.map(|v| v.value()))
    }

    pub fn put_pr(&self, repo_id: u64, number: u64, record: &PrRecord) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut prs = txn.open_table(PRS)?;
            prs.insert(PrKey { repo_id, number }, record.clone())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn list_prs(&self, repo_id: u64) -> Result<Vec<(u64, PrRecord)>> {
        let txn = self.db.begin_read()?;
        let prs = txn.open_table(PRS)?;
        let mut out = Vec::new();
        for entry in prs.iter()? {
            let (key, record) = entry?;
            let key = key.value();
            if key.repo_id == repo_id {
                out.push((key.number, record.value()));
            }
        }
        Ok(out)
    }

    pub fn put_head(&self, repo_id: u64, number: u64, record: &HeadRecord) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut heads = txn.open_table(HEADS)?;
            heads.insert(PrKey { repo_id, number }, record.clone())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get_head(&self, repo_id: u64, number: u64) -> Result<Option<HeadRecord>> {
        let txn = self.db.begin_read()?;
        let heads = txn.open_table(HEADS)?;
        let key = PrKey { repo_id, number };
        Ok(heads.get(&key)?.map(|value| value.value()))
    }

    pub fn list_watches(&self, repo_id: u64) -> Result<Vec<(u64, WatchRecord)>> {
        let txn = self.db.begin_read()?;
        let watches = txn.open_table(WATCHES)?;
        let mut out = Vec::new();
        for entry in watches.iter()? {
            let (key, record) = entry?;
            let key = key.value();
            if key.repo_id == repo_id {
                out.push((key.number, record.value()));
            }
        }
        Ok(out)
    }

    /// All queued PRs on `base`, in landing order.
    pub fn queued(&self, repo_id: u64, base: &str) -> Result<Vec<(u64, PrRecord)>> {
        let mut queued: Vec<(i64, u64, PrRecord)> = self
            .list_prs(repo_id)?
            .into_iter()
            .filter(|(_, pr)| pr.base == base && pr.state == State::Queued.as_u8())
            .map(|(number, pr)| (pr.enqueued_at, number, pr))
            .collect();
        queued.sort_unstable_by_key(|(enqueued_at, number, _)| (*enqueued_at, *number));
        Ok(queued
            .into_iter()
            .map(|(_, number, pr)| (number, pr))
            .collect())
    }

    pub fn next_queued(&self, repo_id: u64, base: &str) -> Result<Option<(u64, PrRecord)>> {
        Ok(self.queued(repo_id, base)?.into_iter().next())
    }

    /// Number of queued PRs on `base` that precede `number` in queue order.
    /// Returns `None` when `number` is not itself queued.
    pub fn queued_ahead(&self, repo_id: u64, base: &str, number: u64) -> Result<Option<usize>> {
        let mut queued: Vec<(i64, u64)> = self
            .list_prs(repo_id)?
            .into_iter()
            .filter(|(_, pr)| pr.base == base && pr.state == State::Queued.as_u8())
            .map(|(number, pr)| (pr.enqueued_at, number))
            .collect();
        queued.sort_unstable();
        Ok(queued.iter().position(|(_, queued)| *queued == number))
    }

    pub fn active(&self, repo_id: u64, base: &str) -> Result<Option<u64>> {
        let txn = self.db.begin_read()?;
        let active = txn.open_table(ACTIVE)?;
        let key = BaseKey {
            repo_id,
            base: base.to_owned(),
        };
        Ok(active.get(&key)?.map(|v| v.value()))
    }

    /// Every active base for a repository. Used when the config fallback means
    /// the active attempt may not be on a single known base.
    pub fn list_active(&self, repo_id: u64) -> Result<Vec<(String, u64)>> {
        let txn = self.db.begin_read()?;
        let active = txn.open_table(ACTIVE)?;
        let mut out = Vec::new();
        for entry in active.iter()? {
            let (key, value) = entry?;
            let key = key.value();
            if key.repo_id == repo_id {
                out.push((key.base, value.value()));
            }
        }
        Ok(out)
    }

    /// Drop a stale ACTIVE record (recovery only).
    pub fn clear_active(&self, repo_id: u64, base: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut active = txn.open_table(ACTIVE)?;
            let key = BaseKey {
                repo_id,
                base: base.to_owned(),
            };
            active.remove(&key)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Insert a webhook delivery. Returns `true` if this delivery is new.
    pub fn insert_event(&self, delivery: &str, event: EventRecord) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let is_new = {
            let mut events = txn.open_table(EVENTS)?;
            events.insert(delivery, event)?.is_none()
        };
        txn.commit()?;
        Ok(is_new)
    }

    /// Drop webhook dedupe entries received before `before` (Unix seconds).
    pub fn prune_events(&self, before: i64) -> Result<usize> {
        let txn = self.db.begin_write()?;
        let mut removed = 0;
        {
            let mut events = txn.open_table(EVENTS)?;
            let stale: Vec<String> = {
                let mut stale = Vec::new();
                for entry in events.iter()? {
                    let (key, record) = entry?;
                    if record.value().received_at < before {
                        stale.push(key.value().to_owned());
                    }
                }
                stale
            };
            for key in stale {
                if events.remove(key.as_str())?.is_some() {
                    removed += 1;
                }
            }
        }
        txn.commit()?;
        Ok(removed)
    }

    pub fn enqueue(
        &self,
        repo_id: u64,
        number: u64,
        by: Option<(&str, u64)>,
        patch_id: &str,
        now: i64,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut prs = txn.open_table(PRS)?;
            let key = PrKey { repo_id, number };
            let mut pr = prs
                .get(&key)?
                .with_context(|| format!("PR #{number} is not tracked"))?
                .value();
            if pr.is_active()? {
                bail!("PR #{number} is already being processed");
            }
            pr.state = State::Queued.as_u8();
            pr.enqueued_at = now;
            pr.enqueued_by = by.map(|(login, _)| login.to_owned());
            pr.enqueued_by_id = by.map(|(_, id)| id);
            pr.enqueued_patch_id = Some(patch_id.to_owned());
            pr.attempts = 0;
            pr.last_error = None;
            pr.updated_at = now;
            prs.insert(key, pr)?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn set_state(&self, repo_id: u64, number: u64, state: State, now: i64) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut prs = txn.open_table(PRS)?;
            let key = PrKey { repo_id, number };
            let mut pr = prs
                .get(&key)?
                .with_context(|| format!("PR #{number} is not tracked"))?
                .value();
            pr.state = state.as_u8();
            pr.updated_at = now;
            prs.insert(key, pr)?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn set_patch(&self, repo_id: u64, number: u64, patch_id: &str, now: i64) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut prs = txn.open_table(PRS)?;
            let key = PrKey { repo_id, number };
            let mut pr = prs
                .get(&key)?
                .with_context(|| format!("PR #{number} is not tracked"))?
                .value();
            pr.patch_id = patch_id.to_owned();
            pr.updated_at = now;
            prs.insert(key, pr)?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn set_head(
        &self,
        repo_id: u64,
        number: u64,
        head_ref: &str,
        head_sha: &str,
        patch_id: &str,
        now: i64,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut prs = txn.open_table(PRS)?;
            let key = PrKey { repo_id, number };
            let mut pr = prs
                .get(&key)?
                .with_context(|| format!("PR #{number} is not tracked"))?
                .value();
            pr.head_ref = head_ref.to_owned();
            pr.head_sha = head_sha.to_owned();
            pr.patch_id = patch_id.to_owned();
            pr.updated_at = now;
            prs.insert(key, pr)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Move a PR to `excluded`, cancelling any active attempt.
    pub fn exclude(&self, repo_id: u64, number: u64, now: i64) -> Result<Option<String>> {
        let txn = self.db.begin_write()?;
        let base = {
            let mut prs = txn.open_table(PRS)?;
            let key = PrKey { repo_id, number };
            let mut pr = prs
                .get(&key)?
                .with_context(|| format!("PR #{number} is not tracked"))?
                .value();
            let base = pr.base.clone();
            pr.state = State::Excluded.as_u8();
            pr.enqueued_by = None;
            pr.enqueued_by_id = None;
            pr.enqueued_patch_id = None;
            pr.updated_at = now;
            prs.insert(key, pr)?;
            base
        };
        {
            let mut active = txn.open_table(ACTIVE)?;
            let key = BaseKey {
                repo_id,
                base: base.clone(),
            };
            let current = active.get(&key)?.map(|value| value.value());
            if current == Some(number) {
                active.remove(&key)?;
            }
        }
        txn.commit()?;
        Ok(Some(base))
    }

    /// Move a PR to `candidate`, cancelling any active attempt and clearing the
    /// enqueue fields. Used when a PR is or becomes a draft.
    pub fn dequeue_for_draft(&self, repo_id: u64, number: u64, now: i64) -> Result<()> {
        let txn = self.db.begin_write()?;
        let base = {
            let mut prs = txn.open_table(PRS)?;
            let key = PrKey { repo_id, number };
            let mut pr = prs
                .get(&key)?
                .with_context(|| format!("PR #{number} is not tracked"))?
                .value();
            let base = pr.base.clone();
            pr.state = State::Candidate.as_u8();
            pr.enqueued_by = None;
            pr.enqueued_by_id = None;
            pr.enqueued_patch_id = None;
            pr.updated_at = now;
            prs.insert(key, pr)?;
            base
        };
        {
            let mut active = txn.open_table(ACTIVE)?;
            let key = BaseKey { repo_id, base };
            if active.get(&key)?.map(|value| value.value()) == Some(number) {
                active.remove(&key)?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Start an attempt, enforcing I2 (one active attempt per repo/base).
    /// Returns the new generation.
    pub fn begin_attempt(
        &self,
        repo_id: u64,
        number: u64,
        base_oid: &str,
        head_before: &str,
        tested_sha: &str,
        now: i64,
    ) -> Result<u64> {
        let txn = self.db.begin_write()?;
        let generation = {
            let mut prs = txn.open_table(PRS)?;
            let mut active = txn.open_table(ACTIVE)?;
            let mut attempts = txn.open_table(ATTEMPTS)?;

            let key = PrKey { repo_id, number };
            let mut pr = prs
                .get(&key)?
                .with_context(|| format!("PR #{number} is not tracked"))?
                .value();

            let active_key = BaseKey {
                repo_id,
                base: pr.base.clone(),
            };
            if let Some(current) = active.get(&active_key)?
                && current.value() != number
            {
                bail!(
                    "another PR (#{}) is already being processed on {}",
                    current.value(),
                    pr.base
                );
            }

            let generation = pr.generation + 1;
            pr.state = State::Rebasing.as_u8();
            pr.base_oid = Some(base_oid.to_owned());
            pr.tested_sha = Some(tested_sha.to_owned());
            pr.generation = generation;
            pr.updated_at = now;
            prs.insert(key, pr)?;

            active.insert(active_key, number)?;
            attempts.insert(
                AttemptKey {
                    repo_id,
                    number,
                    generation,
                },
                AttemptRecord {
                    head_before: head_before.to_owned(),
                    head_after: tested_sha.to_owned(),
                    base_oid: base_oid.to_owned(),
                    run_id: None,
                    conclusion: None,
                    started_at: now,
                    finished_at: None,
                },
            )?;
            generation
        };
        txn.commit()?;
        Ok(generation)
    }

    pub fn set_check_run(
        &self,
        repo_id: u64,
        number: u64,
        id: u64,
        sha: &str,
        now: i64,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut prs = txn.open_table(PRS)?;
            let key = PrKey { repo_id, number };
            let mut pr = prs
                .get(&key)?
                .with_context(|| format!("PR #{number} is not tracked"))?
                .value();
            pr.check_run_id = Some(id);
            pr.check_run_sha = Some(sha.to_owned());
            pr.updated_at = now;
            prs.insert(key, pr)?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn set_run(
        &self,
        repo_id: u64,
        number: u64,
        run_id: Option<u64>,
        state: State,
        now: i64,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut prs = txn.open_table(PRS)?;
            let key = PrKey { repo_id, number };
            let mut pr = prs
                .get(&key)?
                .with_context(|| format!("PR #{number} is not tracked"))?
                .value();
            pr.run_id = run_id;
            pr.state = state.as_u8();
            pr.updated_at = now;
            prs.insert(key, pr)?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn finish_attempt(
        &self,
        repo_id: u64,
        number: u64,
        state: State,
        conclusion: Option<&str>,
        error: Option<&str>,
        now: i64,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        let base = {
            let mut prs = txn.open_table(PRS)?;
            let key = PrKey { repo_id, number };
            let mut pr = prs
                .get(&key)?
                .with_context(|| format!("PR #{number} is not tracked"))?
                .value();
            let base = pr.base.clone();
            pr.state = state.as_u8();
            pr.last_error = error.map(str::to_owned);
            pr.updated_at = now;
            if !state.is_active() {
                pr.run_id = None;
            }
            prs.insert(key, pr.clone())?;
            (base, pr.generation)
        };
        {
            let mut attempts = txn.open_table(ATTEMPTS)?;
            let key = AttemptKey {
                repo_id,
                number,
                generation: base.1,
            };
            let previous = attempts.remove(&key)?.map(|found| found.value());
            if let Some(mut attempt) = previous {
                attempt.conclusion = conclusion.map(str::to_owned);
                attempt.finished_at = Some(now);
                attempts.insert(key, attempt)?;
            }
        }
        {
            let mut active = txn.open_table(ACTIVE)?;
            let key = BaseKey {
                repo_id,
                base: base.0,
            };
            let current = active.get(&key)?.map(|value| value.value());
            if current == Some(number) {
                active.remove(&key)?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Record an attempt outcome without changing PR state (used by user runs).
    pub fn record_attempt(&self, repo_id: u64, number: u64, record: AttemptRecord) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let prs = txn.open_table(PRS)?;
            let mut attempts = txn.open_table(ATTEMPTS)?;
            let key = PrKey { repo_id, number };
            let pr = prs
                .get(&key)?
                .with_context(|| format!("PR #{number} is not tracked"))?
                .value();
            attempts.insert(
                AttemptKey {
                    repo_id,
                    number,
                    generation: pr.generation.max(1),
                },
                record,
            )?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn set_last_run(&self, repo_id: u64, number: u64, run_id: u64, now: i64) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut prs = txn.open_table(PRS)?;
            let key = PrKey { repo_id, number };
            let mut pr = prs
                .get(&key)?
                .with_context(|| format!("PR #{number} is not tracked"))?
                .value();
            pr.last_run_at = Some(now);
            pr.last_run_id = Some(run_id);
            pr.updated_at = now;
            prs.insert(key, pr)?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn set_watch(&self, repo_id: u64, number: u64, watch: &WatchRecord) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut watches = txn.open_table(WATCHES)?;
            watches.insert(PrKey { repo_id, number }, watch.clone())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get_watch(&self, repo_id: u64, number: u64) -> Result<Option<WatchRecord>> {
        let txn = self.db.begin_read()?;
        let watches = txn.open_table(WATCHES)?;
        Ok(watches
            .get(&PrKey { repo_id, number })?
            .map(|value| value.value()))
    }

    pub fn clear_watch(&self, repo_id: u64, number: u64) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut watches = txn.open_table(WATCHES)?;
            watches.remove(&PrKey { repo_id, number })?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn set_dependency(
        &self,
        repo_id: u64,
        number: u64,
        record: &DependencyRecord,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut dependencies = txn.open_table(DEPENDENCIES)?;
            dependencies.insert(PrKey { repo_id, number }, record.clone())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get_dependency(&self, repo_id: u64, number: u64) -> Result<Option<DependencyRecord>> {
        let txn = self.db.begin_read()?;
        let dependencies = txn.open_table(DEPENDENCIES)?;
        Ok(dependencies
            .get(&PrKey { repo_id, number })?
            .map(|value| value.value()))
    }

    pub fn clear_dependency(&self, repo_id: u64, number: u64) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut dependencies = txn.open_table(DEPENDENCIES)?;
            dependencies.remove(&PrKey { repo_id, number })?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Whether `from` already reaches `target` through dependency edges. Used
    /// to reject a new edge that would close a cycle (including a self edge).
    /// A pre-existing cycle is also treated as reachable: the data is invalid
    /// and no new edge should join it.
    pub fn dependency_reaches(&self, repo_id: u64, from: u64, target: u64) -> Result<bool> {
        let mut current = from;
        let mut seen = HashSet::new();
        while seen.insert(current) {
            if current == target {
                return Ok(true);
            }
            let Some(record) = self.get_dependency(repo_id, current)? else {
                return Ok(false);
            };
            current = record.on;
        }
        Ok(true)
    }

    pub fn put_mirror(
        &self,
        repo_id: u64,
        number: u64,
        name: &str,
        record: &MirrorRecord,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut mirrors = txn.open_table(MIRRORS)?;
            mirrors.insert(
                MirrorKey {
                    repo_id,
                    number,
                    name: name.to_owned(),
                },
                record.clone(),
            )?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn list_mirrors(&self, repo_id: u64, number: u64) -> Result<Vec<(String, MirrorRecord)>> {
        let txn = self.db.begin_read()?;
        let mirrors = txn.open_table(MIRRORS)?;
        let start = MirrorKey {
            repo_id,
            number,
            name: String::new(),
        };
        let mut out = Vec::new();
        for entry in mirrors.range(start..)? {
            let (key, record) = entry?;
            let key = key.value();
            if key.repo_id != repo_id || key.number != number {
                break;
            }
            out.push((key.name, record.value()));
        }
        Ok(out)
    }

    pub fn remove_mirror(&self, repo_id: u64, number: u64, name: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut mirrors = txn.open_table(MIRRORS)?;
            mirrors.remove(&MirrorKey {
                repo_id,
                number,
                name: name.to_owned(),
            })?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn add_comment_id(&self, repo_id: u64, number: u64, id: u64) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut comments = txn.open_table(COMMENTS)?;
            let key = PrKey { repo_id, number };
            let mut list = comments
                .get(&key)?
                .map(|value| value.value())
                .unwrap_or_default();
            if !list.ids.contains(&id) {
                list.ids.push(id);
            }
            comments.insert(key, list)?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn take_comment_ids(&self, repo_id: u64, number: u64) -> Result<Vec<u64>> {
        let txn = self.db.begin_write()?;
        let ids = {
            let mut comments = txn.open_table(COMMENTS)?;
            comments
                .remove(&PrKey { repo_id, number })?
                .map(|value| value.value().ids)
                .unwrap_or_default()
        };
        txn.commit()?;
        Ok(ids)
    }

    pub fn config_notice(&self, repo_id: u64, number: u64) -> Result<Option<ConfigNoticeRecord>> {
        let txn = self.db.begin_read()?;
        let notices = txn.open_table(CONFIG_NOTICES)?;
        Ok(notices
            .get(&PrKey { repo_id, number })?
            .map(|value| value.value()))
    }

    pub fn put_config_notice(
        &self,
        repo_id: u64,
        number: u64,
        record: &ConfigNoticeRecord,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut notices = txn.open_table(CONFIG_NOTICES)?;
            notices.insert(PrKey { repo_id, number }, record.clone())?;
        }
        txn.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> i64 {
        1_700_000_000
    }

    fn pr(base: &str) -> PrRecord {
        PrRecord {
            author: "serephus".into(),
            author_id: 1,
            base: base.into(),
            head_ref: "feature".into(),
            head_sha: "a".repeat(40),
            state: State::Candidate.as_u8(),
            base_oid: None,
            tested_sha: None,
            check_run_id: None,
            check_run_sha: None,
            run_id: None,
            patch_id: "p1".into(),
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

    #[test]
    fn mirror_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        let record = MirrorRecord {
            id: 7,
            sha: "a".repeat(40),
            status: "completed".into(),
            conclusion: Some("success".into()),
            details_url: Some("https://example.test/job/1".into()),
        };
        storage.put_mirror(1, 2, "Nix Build", &record).unwrap();
        let mirrors = storage.list_mirrors(1, 2).unwrap();
        assert_eq!(mirrors.len(), 1);
        assert_eq!(mirrors[0].0, "Nix Build");
        assert_eq!(mirrors[0].1.id, 7);
        assert_eq!(mirrors[0].1.conclusion.as_deref(), Some("success"));

        assert!(storage.list_mirrors(9, 9).unwrap().is_empty());
        storage.remove_mirror(1, 2, "Nix Build").unwrap();
        assert!(storage.list_mirrors(1, 2).unwrap().is_empty());
    }

    #[test]
    fn event_dedupe() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        let event = EventRecord {
            repo_id: 1,
            kind: "pull_request".into(),
            payload: Vec::new(),
            received_at: now(),
        };
        assert!(storage.insert_event("d1", event.clone()).unwrap());
        assert!(!storage.insert_event("d1", event).unwrap());
    }

    #[test]
    fn prune_events_drops_old_deliveries() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        let event = |received_at| EventRecord {
            repo_id: 1,
            kind: "pull_request".into(),
            payload: Vec::new(),
            received_at,
        };
        assert!(storage.insert_event("old", event(100)).unwrap());
        assert!(storage.insert_event("new", event(200)).unwrap());

        assert_eq!(storage.prune_events(150).unwrap(), 1);
        assert!(storage.insert_event("old", event(300)).unwrap());
        assert!(!storage.insert_event("new", event(400)).unwrap());
    }

    #[test]
    fn fresh_database_is_readable() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        assert!(storage.list_repos().unwrap().is_empty());
        assert!(storage.list_prs(1).unwrap().is_empty());
        assert!(storage.get_pr(1, 1).unwrap().is_none());
        assert!(storage.active(1, "main").unwrap().is_none());
        assert!(storage.next_queued(1, "main").unwrap().is_none());
        assert!(storage.get_watch(1, 1).unwrap().is_none());
    }

    #[test]
    fn watch_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        let watch = WatchRecord {
            head_sha: "a".repeat(40),
            requested_at: 123,
            dispatch_comment_id: None,
        };
        storage.set_watch(1, 2, &watch).unwrap();
        assert_eq!(
            storage.get_watch(1, 2).unwrap().unwrap().head_sha,
            watch.head_sha
        );
        storage.clear_watch(1, 2).unwrap();
        assert!(storage.get_watch(1, 2).unwrap().is_none());
    }

    #[test]
    fn list_watches_filters_by_repo() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        let watch = WatchRecord {
            head_sha: "a".repeat(40),
            requested_at: 123,
            dispatch_comment_id: None,
        };
        storage.set_watch(1, 2, &watch).unwrap();
        storage.set_watch(1, 3, &watch).unwrap();
        storage.set_watch(2, 2, &watch).unwrap();
        let mut numbers: Vec<u64> = storage
            .list_watches(1)
            .unwrap()
            .into_iter()
            .map(|(number, _)| number)
            .collect();
        numbers.sort_unstable();
        assert_eq!(numbers, vec![2, 3]);
        assert!(storage.list_watches(3).unwrap().is_empty());
    }

    #[test]
    fn check_run_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        storage.put_pr(1, 2, &pr("main")).unwrap();
        storage
            .set_check_run(1, 2, 42, &"a".repeat(40), now())
            .unwrap();
        let stored = storage.get_pr(1, 2).unwrap().unwrap();
        assert_eq!(stored.check_run_id, Some(42));
        assert_eq!(stored.check_run_sha, Some("a".repeat(40)));
    }

    #[test]
    fn comment_ids_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        storage.add_comment_id(1, 2, 10).unwrap();
        storage.add_comment_id(1, 2, 11).unwrap();
        storage.add_comment_id(1, 2, 10).unwrap();
        assert_eq!(storage.take_comment_ids(1, 2).unwrap(), vec![10, 11]);
        assert!(storage.take_comment_ids(1, 2).unwrap().is_empty());
    }

    #[test]
    fn config_notice_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        assert!(storage.config_notice(1, 2).unwrap().is_none());
        storage
            .put_config_notice(
                1,
                2,
                &ConfigNoticeRecord {
                    error: "invalid config".into(),
                    comment_id: Some(10),
                    updated_at: now(),
                },
            )
            .unwrap();
        let stored = storage.config_notice(1, 2).unwrap().unwrap();
        assert_eq!(stored.error, "invalid config");
        assert_eq!(stored.comment_id, Some(10));
    }

    #[test]
    fn one_active_attempt_per_base() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        storage.put_pr(1, 1, &pr("main")).unwrap();
        storage.put_pr(1, 2, &pr("main")).unwrap();

        storage.begin_attempt(1, 1, "b", "h", "t", now()).unwrap();
        assert_eq!(storage.list_active(1).unwrap(), vec![("main".into(), 1)]);
        assert!(storage.begin_attempt(1, 2, "b", "h", "t", now()).is_err());
        storage
            .finish_attempt(1, 1, State::Failed, Some("failure"), None, now())
            .unwrap();
        storage.begin_attempt(1, 2, "b", "h", "t", now()).unwrap();
        assert_eq!(storage.list_active(1).unwrap(), vec![("main".into(), 2)]);
    }

    #[test]
    fn exclude_clears_active_and_enqueue() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        storage.put_pr(1, 1, &pr("main")).unwrap();
        storage
            .enqueue(1, 1, Some(("serephus", 1)), "p1", now())
            .unwrap();
        storage.begin_attempt(1, 1, "b", "h", "t", now()).unwrap();
        storage.exclude(1, 1, now()).unwrap();

        let after = storage.get_pr(1, 1).unwrap().unwrap();
        assert_eq!(after.state, State::Excluded.as_u8());
        assert!(after.enqueued_by.is_none());
        assert_eq!(storage.active(1, "main").unwrap(), None);
    }

    #[test]
    fn draft_clears_active_and_enqueue() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        storage.put_pr(1, 1, &pr("main")).unwrap();
        storage
            .enqueue(1, 1, Some(("serephus", 1)), "p1", now())
            .unwrap();
        storage.begin_attempt(1, 1, "b", "h", "t", now()).unwrap();
        storage.dequeue_for_draft(1, 1, now()).unwrap();

        let after = storage.get_pr(1, 1).unwrap().unwrap();
        assert_eq!(after.state, State::Candidate.as_u8());
        assert!(after.enqueued_by.is_none());
        assert_eq!(storage.active(1, "main").unwrap(), None);
    }

    #[test]
    fn queue_order_by_enqueued_at() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        let mut a = pr("main");
        a.enqueued_at = 20;
        a.state = State::Queued.as_u8();
        let mut b = pr("main");
        b.enqueued_at = 10;
        b.state = State::Queued.as_u8();
        storage.put_pr(1, 1, &a).unwrap();
        storage.put_pr(1, 2, &b).unwrap();

        let (number, _) = storage.next_queued(1, "main").unwrap().unwrap();
        assert_eq!(number, 2);
    }

    #[test]
    fn queued_position_matches_queue_order() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        let mut first = pr("main");
        first.enqueued_at = 10;
        first.state = State::Queued.as_u8();
        let mut second = pr("main");
        second.enqueued_at = 20;
        second.state = State::Queued.as_u8();
        let mut third = pr("main");
        third.enqueued_at = 30;
        third.state = State::Queued.as_u8();
        storage.put_pr(1, 1, &first).unwrap();
        storage.put_pr(1, 2, &second).unwrap();
        storage.put_pr(1, 3, &third).unwrap();

        assert_eq!(storage.queued_ahead(1, "main", 1).unwrap(), Some(0));
        assert_eq!(storage.queued_ahead(1, "main", 2).unwrap(), Some(1));
        assert_eq!(storage.queued_ahead(1, "main", 3).unwrap(), Some(2));
        assert_eq!(storage.queued_ahead(1, "other", 1).unwrap(), None);
        storage.put_pr(1, 4, &pr("main")).unwrap();
        assert_eq!(storage.queued_ahead(1, "main", 4).unwrap(), None);
    }

    #[test]
    fn dependency_roundtrip_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        let record = DependencyRecord {
            on: 3,
            requested_by: "serephus".into(),
            requested_by_id: 1,
            created_at: now(),
        };
        storage.set_dependency(1, 2, &record).unwrap();
        assert_eq!(storage.get_dependency(1, 2).unwrap().unwrap().on, 3);
        assert!(storage.get_dependency(1, 3).unwrap().is_none());

        storage.clear_dependency(1, 2).unwrap();
        assert!(storage.get_dependency(1, 2).unwrap().is_none());
    }

    #[test]
    fn dependency_cycles_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        let dep = |on| DependencyRecord {
            on,
            requested_by: "serephus".into(),
            requested_by_id: 1,
            created_at: now(),
        };
        // 2 -> 3 -> 4
        storage.set_dependency(1, 2, &dep(3)).unwrap();
        storage.set_dependency(1, 3, &dep(4)).unwrap();

        assert!(!storage.dependency_reaches(1, 3, 2).unwrap());
        assert!(storage.dependency_reaches(1, 2, 2).unwrap());
        assert!(storage.dependency_reaches(1, 2, 4).unwrap());
        assert!(!storage.dependency_reaches(1, 4, 2).unwrap());

        // A pre-existing cycle is treated as blocking a new edge.
        storage.set_dependency(1, 4, &dep(2)).unwrap();
        assert!(storage.dependency_reaches(1, 2, 9).unwrap());
    }

    #[test]
    fn queued_lists_in_landing_order() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().join("db.redb")).unwrap();
        let mut late = pr("main");
        late.enqueued_at = 20;
        late.state = State::Queued.as_u8();
        let mut early = pr("main");
        early.enqueued_at = 10;
        early.state = State::Queued.as_u8();
        let mut excluded = pr("main");
        excluded.enqueued_at = 5;
        excluded.state = State::Candidate.as_u8();
        storage.put_pr(1, 1, &late).unwrap();
        storage.put_pr(1, 2, &early).unwrap();
        storage.put_pr(1, 3, &excluded).unwrap();

        let numbers: Vec<u64> = storage
            .queued(1, "main")
            .unwrap()
            .into_iter()
            .map(|(number, _)| number)
            .collect();
        assert_eq!(numbers, vec![2, 1]);
    }
}
