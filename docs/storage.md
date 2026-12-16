# Storage: redb 4.4

One file (`anastome.redb`), one writer process, ACID transactions, typed tables.
No SQL, no migration framework, no external service.

Everything below lives in `src/storage.rs`. The encoding is internal: `State` is
stored as `u8`, timestamps as Unix seconds (`i64`).

## Tables

```rust
use redb::{Database, TableDefinition};
use redb_derive::{Key, Value};

const FORMAT_VERSION: u64 = 1;

const META:     TableDefinition<&str, u64>               = TableDefinition::new("meta");
const REPOS:    TableDefinition<u64, RepoRecord>         = TableDefinition::new("repos");
const PRS:      TableDefinition<PrKey, PrRecord>         = TableDefinition::new("prs");
const ACTIVE:   TableDefinition<BaseKey, u64>            = TableDefinition::new("active");
const ATTEMPTS: TableDefinition<AttemptKey, AttemptRecord> = TableDefinition::new("attempts");
const EVENTS:   TableDefinition<&str, EventRecord>       = TableDefinition::new("events");
const WATCHES:  TableDefinition<PrKey, WatchRecord>      = TableDefinition::new("run_watches");
const COMMENTS: TableDefinition<PrKey, CommentIds>       = TableDefinition::new("comments");
const DEPENDENCIES: TableDefinition<PrKey, DependencyRecord> =
    TableDefinition::new("dependencies");
const HEADS:    TableDefinition<PrKey, HeadRecord>         = TableDefinition::new("heads");
```

| Table | Key → Value | Notes |
|---|---|---|
| `META` | `&str` → `u64` | `"format_version"` |
| `REPOS` | repo id → `RepoRecord` | repo id is GitHub's numeric id |
| `PRS` | `(repo_id, number)` → `PrRecord` | source of truth for queue state |
| `ACTIVE` | `(repo_id, base)` → PR number | I2 guard, one per base |
| `ATTEMPTS` | `(repo_id, number, generation)` → `AttemptRecord` | audit trail |
| `EVENTS` | delivery id → `EventRecord` | webhook dedupe |
| `WATCHES` | `(repo_id, number)` → `WatchRecord` | user-triggered run to report |
| `COMMENTS` | `(repo_id, number)` → `CommentIds` | transient status comments to remove |
| `DEPENDENCIES` | `(repo_id, number)` → `DependencyRecord` | PR this PR waits for |
| `HEADS` | `(repo_id, number)` → `HeadRecord` | fork repository and maintainer-edit permission |

No `QUEUE` index and no approvals table. The next queued PR is the minimum
`enqueued_at` among `PRS` records with `state == queued` for that
`(repo_id, base)`. Enqueue provenance lives on the PR record itself. Tens of
records per repo; a scan per tick is cheaper than an index that can drift.

`DEPENDENCIES` and `HEADS` are additive: they are opened on startup like the
other tables, so an existing database does not need a format-version bump. The
dependency edge and fork-head metadata are kept out of `PrRecord` to preserve
the on-disk record layout.

## Records

```rust
#[derive(Key, Value, Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PrKey { repo_id: u64, number: u64 }

#[derive(Key, Value, Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct BaseKey { repo_id: u64, base: String }

#[derive(Key, Value, Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct AttemptKey { repo_id: u64, number: u64, generation: u64 }

#[derive(Value, Debug, Clone)]
struct RepoRecord {
    installation_id: u64,
    owner: String,
    name: String,
    default_branch: String,
    activated_at: i64,
    config_sha: Option<String>,
    config_yaml: Option<String>,
    updated_at: i64,
}

#[derive(Value, Debug, Clone)]
struct PrRecord {
    author: String,
    author_id: u64,
    base: String,
    head_ref: String,
    head_sha: String,               // last observed remote head
    state: u8,                      // State enum
    base_oid: Option<String>,       // base tip of the current attempt
    tested_sha: Option<String>,     // exact commit CI must report on (I3)
    check_run_id: Option<u64>,      // the `anastome` gate run
    check_run_sha: Option<String>,  // its head
    run_id: Option<u64>,            // queue attempt run
    patch_id: String,               // current diff identity
    enqueued_by: Option<String>,    // None = auto-enqueued
    enqueued_by_id: Option<u64>,
    enqueued_patch_id: Option<String>, // diff the enqueue was issued for (I7)
    attempts: u32,
    generation: u64,
    enqueued_at: i64,
    comment_id: Option<u64>,        // sticky status comment
    last_run_at: Option<i64>,       // user-triggered run cooldown
    last_run_id: Option<u64>,       // most recent user-triggered run
    last_error: Option<String>,
    updated_at: i64,
}

#[derive(Value, Debug, Clone)]
struct AttemptRecord {
    head_before: String,
    head_after: String,
    base_oid: String,
    run_id: Option<u64>,
    conclusion: Option<String>,
    started_at: i64,
    finished_at: Option<i64>,
}

#[derive(Value, Debug, Clone)]
struct EventRecord {
    repo_id: u64,
    kind: String,
    payload: Vec<u8>,
    received_at: i64,
}

#[derive(Value, Debug, Clone)]
struct DependencyRecord {
    on: u64,                // the PR this PR must wait for
    requested_by: String,
    requested_by_id: u64,
    created_at: i64,
}

#[derive(Value, Debug, Clone)]
struct HeadRecord {
    repo_full_name: Option<String>,     // None for a deleted fork
    maintainer_can_modify: bool,
}
```

`PrKey`/`BaseKey`/`AttemptKey` derive `Key` *and* `Value` (redb's `Key: Value`
bound). `String` implements both, so string fields in keys are fine.

## State enum

```rust
#[repr(u8)]
enum State { Candidate = 0, Queued = 1, Rebasing = 2, Dispatching = 3,
             Testing = 4, Merging = 5, Failed = 6, Merged = 7, Excluded = 8 }

impl State {
    fn from_u8(v: u8) -> Result<Self>;
    fn is_active(self) -> bool {
        matches!(self, Self::Rebasing | Self::Dispatching | Self::Testing | Self::Merging)
    }
}
```

## Enqueue validity (I7)

`enqueued_patch_id` is the identity of the diff at the moment of enqueue, and
`enqueued_by` is provenance only (`None` = the auto path, `Some` = a command).

- **Auto-author** (`enqueue.auto_authors`): a push re-queues an eligible PR
  (not a draft, no exclude label) and refreshes `enqueued_patch_id`. From
  `failed`, only a **changed patch** re-queues it; an unchanged patch (empty
  commit, plain rebase, `run --rebase`) leaves it `failed`.
- **Non-auto author**: a changed patch voids the manual enqueue
  (`queued`/`failed` → `candidate`) and clears the enqueue fields. An unchanged
  patch leaves the state as it was. A rebase preserves the patch, so the
  enqueue survives.
- A `candidate` PR is (re)enqueued only by a matching auto-author or
  `@anastome enqueue`. `failed` never retries by itself.

`patch_id` is computed as:

```bash
git diff "$(git merge-base "$B" "$H")" "$H" | git patch-id --stable
```

## Transactions

Every transition is one write transaction: read, validate, write state,
`ACTIVE`, and `ATTEMPTS` together. redb serialises writers, so this is atomic
without application-level locking.

### Begin an attempt (I2)

```rust
let txn = db.begin_write()?;
{
    let mut prs = txn.open_table(PRS)?;
    let mut active = txn.open_table(ACTIVE)?;
    let mut attempts = txn.open_table(ATTEMPTS)?;

    let key = PrKey { repo_id, number };
    let mut pr = prs.get_owned(&key)?.ok_or(Error::UnknownPr)?.value();

    let base_key = BaseKey { repo_id, base: pr.base.clone() };
    if let Some(cur) = active.get_owned(&base_key)? {
        if cur.value() != number {
            return Err(Error::Busy(cur.value()));
        }
    }
    active.insert(base_key, number)?;

    let generation = pr.generation + 1;
    pr.state = State::Rebasing as u8;
    pr.base_oid = Some(base_oid.clone());
    pr.tested_sha = Some(tested_sha.clone());
    pr.generation = generation;
    pr.updated_at = now;
    prs.insert(key, pr)?;

    attempts.insert(
        AttemptKey { repo_id, number, generation },
        AttemptRecord { head_before, head_after: tested_sha, base_oid,
                        run_id: None, conclusion: None, started_at: now, finished_at: None },
    )?;
}
txn.commit()?;
```

On `merged`/`failed`, remove the `ACTIVE` entry in the same transaction that
writes the terminal state. The reconciler also clears stale `ACTIVE` entries.

### Dedupe a webhook

```rust
let txn = db.begin_write()?;
let duplicate = {
    let mut events = txn.open_table(EVENTS)?;
    events.insert(&delivery_id, EventRecord { .. })?.is_some()
};
txn.commit()?;
if duplicate { return Ok(Ack::Duplicate); }
```

`insert` returns the previous value; `Some(_)` means we have seen this delivery.

### Enqueue / re-enqueue

One transaction:

1. read `PrRecord`;
2. validate policy and permission (permission is checked before the txn);
3. set `state = Queued`, `enqueued_at = now`, `enqueued_by = Some(login)`,
   `enqueued_patch_id = Some(pr.patch_id)`;
4. reset `attempts` and `last_error`;
5. for a previously `failed` PR, `generation += 1` and leave `ACTIVE` empty.

### Patch change

On `pull_request.synchronize`, compute the new `patch_id` in the same transaction
that updates `head_sha`:

- auto-enqueued → refresh `enqueued_patch_id`, keep `queued`;
- manually enqueued and `patch_id != enqueued_patch_id` → `candidate`, clear
  `enqueued_by`/`enqueued_by_id`/`enqueued_patch_id`;
- active → abort the attempt first (cancel run, clear `ACTIVE`), then apply the
  rule above.

## Format version

At startup:

```rust
let txn = db.begin_write()?;
{
    let mut meta = txn.open_table(META)?;
    match meta.get("format_version")? {
        None => { meta.insert("format_version", FORMAT_VERSION)?; }
        Some(v) if v.value() == FORMAT_VERSION => {}
        Some(v) => return Err(Error::FormatVersion { found: v.value(), expected: FORMAT_VERSION }),
    }
}
txn.commit()?;
```

Before 1.0, a mismatch refuses to start and tells the operator to run with
`--reset-state`. Real migrations are postponed; the first schema change is the
moment to decide whether they are worth it.

## Backup and maintenance

- Stop the service, copy `anastome.redb`, start. redb has no hot-backup API.
- `Database::compact()` on startup (or weekly) reclaims space.
- File mode `0600`, owned by the service user, directory `0700`.
- `Durability::Immediate` for state transitions. `Eventual` is not worth the
  risk of losing a transition on power loss.
- Single writer assumption: the process must not be started twice against the
  same file. redb's file lock enforces this; treat a lock error as fatal.
