# anastome — concrete design

**anastome** (from *anastomosis*, the reconnection of branches) is a
self-hostable GitHub merge bot that enforces **semi-linear history**:

```
M0 ─── M1 ──── M2 ─── M3
 \    /  \    /  \   /
  A──B    C──D     E
```

Every PR is rebased onto the current base tip, CI runs on that rebased head, and
only then is it merged with a merge commit. Queue entry is policy-driven: an
author allow-list or an explicit `@anastome enqueue`, but **never** a CI gate.
CI runs once per landing attempt.

Running example: `serephus/anastome`, base `main`, the dispatched workflow
`dev.yml` producing `ubuntu-latest-x86_64-unknown-linux-gnu-stable`,
`ubuntu-latest-x86_64-unknown-linux-gnu-nightly`, and `Nix Build`.

## 1. Invariants

| # | Invariant |
|---|---|
| I1 | Only PRs by an allow-listed author or explicitly enqueued by a user with write access are considered. |
| I2 | At most one attempt per `(repo, base)` is in `rebasing`, `dispatching`, `testing`, or `merging`. |
| I3 | The commit CI tests is exactly the head that gets merged (`sha` on the merge call). |
| I4 | At merge time, `tested_head` is based exactly on the current base tip and `base..tested_head` contains no merge commits. |
| I5 | Every merge commit `M` has `M^1 == previous base tip` and `M^2 == tested_head`. |
| I6 | The bot never uses a ruleset bypass. GitHub's strict up-to-date policy is the final backstop. |
| I7 | A manual enqueue is bound to the diff it was issued for. A push that changes the patch returns the PR to `candidate` unless the author auto-enqueues; a rebase that preserves the patch keeps the enqueue. |

I4 is checked before the merge; I5 after it. I6 makes races fail closed. I7 is
what makes "enqueue once, rebase many times" coherent without GitHub approvals.

## 2. Non-goals (v1)

- GitHub's native review/approval feature. Enqueueing is the approval; it is a
  command from someone with write access, not a review.
- Batching / rollups / speculative parallel checks. Serial by construction.
- Fork PRs whose author did not enable maintainer edits, organization-owned
  forks (which cannot grant maintainer edits), and forks of forks (which GitHub
  does not expose to the App token). Supported direct user-owned fork PRs are
  rebased in place and use a temporary branch in the base repository for
  `workflow_dispatch`.
- Automatic stacked-PR base retargeting. A stacked child must target `base` and
  declare `@anastome depend #parent`; anastome never retargets a PR itself.
- Multiple base branches per repo (storage supports it; config does not).
- Backports, release queues, web UI, priority labels, reviewer assignment.
- Arbitrary command grammar. Three commands: `enqueue`, `run`, and `status`.

## 3. Why not off-the-shelf

- **bors** tests `base + PR` on a synthetic branch and fast-forwards. It never
  rewrites the PR head, so the side branch keeps its old base and I5 fails.
- **GitHub merge queue** offers `merge` (no rebase) or `rebase` (no merge
  commit), and requires PR checks to pass before enqueue.
- **Mergify in-place** does rebase + merge commit, but in-place requires
  single-step CI, which forces required checks into the queue-entry gate.

The combination needed here (policy queue → rebase the real head → test that
head → merge commit) is not shipped by anyone.

## 4. Architecture

```
GitHub ──webhook──► axum /webhook ──► EVENTS (dedupe by delivery id)
                                        │
                                        ▼
                                  coordinator
                                        │  one mpsc per (repo, base)
                    ┌───────────────────┼───────────────────┐
                    ▼                   ▼                   ▼
              worker(anastome, main)   worker(repo2, main)      ...
                    │
        ┌───────────┼────────────┬──────────────┐
        ▼           ▼            ▼              ▼
   git executor  GitHub API   redb           reconciler (45 s)
   (worktree)    (octocrab)   (1 file)       re-derives desired state
```

- **One process**, Tokio multi-thread runtime, `max_concurrent_repos` workers
  (default 2).
- **One worker per `(repo, base)`**, driven by a command channel. Seriality is a
  property of the process model (I2), backed by one `ACTIVE` record in redb.
- **Webhooks are hints; the tick is truth.** Handlers record the event and wake
  the worker; the worker re-reads GitHub state and decides.
- **Git is shelled out.** Rebasing and force-with-lease are too easy to get
  subtly wrong in a library, and the bot never executes PR code.
- **A per-repo mutex serialises git operations**; the bare mirror is shared.

## 5. Storage: redb

redb 4.4, one file (`anastome.redb`), ACID, typed tables, no SQL. One write
transaction at a time; the process is the only writer. Values are Rust structs
with `redb-derive`. Full definitions in `storage.md`.

| Table | Key → Value | Purpose |
|---|---|---|
| `META` | `&str` → `u64` | `format_version` |
| `REPOS` | repo id → `RepoRecord` | installation + cached config |
| `PRS` | `(repo_id, number)` → `PrRecord` | derived state, enqueue provenance |
| `ACTIVE` | `(repo_id, base)` → PR number | I2 guard |
| `ATTEMPTS` | `(repo_id, number, generation)` → `AttemptRecord` | audit log |
| `EVENTS` | delivery id → `EventRecord` | webhook dedupe |

Rules:

- **One transaction per transition.** Read, validate, write `PRS`, `ACTIVE`, and
  `ATTEMPTS` together. A crash never leaves a half-applied transition.
- **I2 is enforced by `ACTIVE`** inside the write transaction, not only by the
  worker.
- **Event dedupe**: `EVENTS.insert(delivery, ...)` returning `Some` means
  duplicate; reply 202 and drop.
- **Queue order** is a scan over `PRS` for `(repo, base, state=queued)`, minimum
  `enqueued_at`. Tens of records; no secondary index to drift.
- **No migrations before 1.0.** `META.format_version` mismatch refuses to start
  with a `--reset-state` instruction.
- **Backup**: stop the service, copy the file. No hot backup.
- `Durability::Immediate` for state transitions.

## 6. States

| State | Meaning | Label | Timeout |
|---|---|---|---|
| `candidate` | policy passes; not auto-enqueued and no valid `enqueue` | — | — |
| `queued` | enqueued (auto or command); waiting for its turn | `-queue` | — |
| `rebasing` | fetch/rebase/push in flight; intent persisted before push | `-queue` | 10 min |
| `dispatching` | dispatch issued, verifying the run for `tested_sha` | `-queue` | 5 min |
| `testing` | run verified, waiting for required checks | `-queue`, `-checks` | `ci.timeout` |
| `merging` | merge call in flight | `-queue`, `-checks` | 2 min |
| `failed` | evicted; **no auto-retry**. A patch-changing push (auto-author) or `@anastome enqueue` retries | `-failed` | — |
| `excluded` | a label in `enqueue.exclude_labels` is present; not eligible | — | — |
| `merged` | terminal | `-merged` | — |

### Managed labels

With `labels.enabled` (the default), the bot keeps `<prefix>-queue`,
`<prefix>-checks`, `<prefix>-failed`, and `<prefix>-merged` in sync with the
state above; `prefix` defaults to `anastome`. The set is **derived from the
persisted state** on every reconcile, not from webhooks, so a restart or a
missed event converges. Only these labels are ever removed; labels added by
people are untouched.

The labels are additive phases: an active PR keeps `-queue` and gains
`-checks` while CI runs. `-failed` replaces the queue labels, and `-merged`
replaces everything once the merge lands. `candidate` and `excluded` carry no
managed label. Creating a label, adding it, or removing it is advisory: an API
failure is logged and never blocks a transition. A PR that closes without a
merge has its managed labels removed.

Label writes can emit `pull_request labeled/unlabeled` events; the bot ignores
its own label events so one transition cannot cause another full reconcile.

```
candidate ──enqueue──► queued ──► rebasing ──► dispatching ──► testing ──► merging ──► merged
    ▲                     │           │             │            │           │
    │                     │           └─────────────┴────────────┴───────────┴──► failed
    └──patch changed──────┘

any live state ──exclude label──► excluded ──label removed──► candidate
```

Transitions:

- **auto-author** (`enqueue.auto_authors`): `candidate → queued` on open,
  synchronize, or ready-for-review.
- **`@anastome enqueue`**: write-access user enqueues any eligible PR, including
  someone else's. Stores `enqueued_by` and `enqueued_patch_id`.
- **push with a changed patch**: if the author is in `enqueue.auto_authors`, the
  PR stays `queued` (refresh `enqueued_patch_id`, move to the back); otherwise a
  manual enqueue is void and the PR returns to `candidate`. A pure rebase (same
  patch) changes nothing either way.
- **exclude label added** (any state except `merged`): cancel a dispatched run, clear
  `ACTIVE`, clear the enqueue fields, and move to `excluded`. This covers
  `candidate` and `queued` (nothing to cancel) and `rebasing`/`dispatching`/
  `testing` (the attempt is aborted). If the label lands after
  `PUT /pulls/N/merge` is already in flight, the merge may still land; the bot
  does not re-enqueue and records the result.
- **exclude label removed**: move to `candidate`. Auto-authors re-enqueue on the
  next tick; manual PRs require `@anastome enqueue` again, because exclusion
  voids the manual enqueue.
- **draft** (any state except merged): cancel an active attempt, clear `ACTIVE`
  and the enqueue fields, and move to `candidate`. Marking ready re-evaluates
  it: auto-authors re-enqueue; manual PRs require a new `@anastome enqueue`.
- **failure** (conflict, red check, timeout): move to `failed` and **stop**. There
  is no automatic retry at failure time; otherwise a conflict would spin forever.
  Recovery is explicit:
  - auto-author + a push that **changes the patch** → `queued` (reset attempts,
    new `enqueued_at`);
  - auto-author + a push that leaves the patch unchanged (empty commit, plain
    rebase, `run --rebase`) → stays `failed`;
  - non-auto author + a patch-changing push → `candidate` (the manual enqueue is
    void and must be re-issued);
  - `@anastome enqueue` → `queued` regardless, resetting attempts.

Editing a PR must not let it block the queue: every re-enqueue takes a new
`enqueued_at`.

## 7. The attempt, step by step

### 7.1 Rebase

State `rebasing`; `(head_before, base_oid, tested_sha)` are written **before**
the push.

```bash
git -C "$MIRROR" fetch --prune origin '+refs/heads/*:refs/remotes/origin/*'
B=$(git -C "$MIRROR" rev-parse "refs/remotes/origin/$BASE")
git -C "$MIRROR" worktree add --detach "$TMP" "$H"
git -C "$TMP" rebase --onto "$B" "$(git -C "$TMP" merge-base "$B" "$H")"
H2=$(git -C "$TMP" rev-parse HEAD)

# only if H2 != H
git -C "$TMP" push \
  --force-with-lease="refs/heads/$BRANCH:$H" \
  origin "HEAD:refs/heads/$BRANCH"
```

Outcomes:

- **up to date and linear**: skip the push, use `H`.
- **rewritten**: use `H2`, force-push with the observed SHA as the lease.
- **conflict**: evict, comment, never auto-resolve.
- **empty** (`rev-list --count B..H2 == 0`): nothing to merge; evict.

Plain `git rebase` drops merge commits created by merging `main` into the branch,
which is what I4 requires.

### 7.2 Dispatch CI

State `dispatching`. Compute the PR's changed paths from the mirror
(`git diff --name-only base_oid...tested_sha`, with renames counted as a
deletion plus an addition), then dispatch only the workflows in `ci.workflows`
whose `paths` filter matches:

```
POST /repos/{o}/{r}/actions/workflows/{workflow}/dispatches
{ "ref": "<head_ref>", "inputs": { "<name>": "<value>" } }
```

`inputs` is optional. The bot reads the workflow at the tested commit and sends
only the built-in inputs it declares (`title`, `commit_message`,
`commit_subject`, `number`, `head_ref`, `head_sha`, `author`); GitHub rejects
undeclared inputs. Workflows can use `title` in a top-level `run-name:` to name
each run after the PR; GitHub has no dispatch API field for run names.

`paths` is a first-match-wins list: a `!` rule excludes, every other rule
includes, and a path that matches no rule is included. An empty or omitted list
therefore always dispatches. A list with no `!` rule can never exclude anything;
it is accepted, but warned about at config load. A `@anastome run` ignores the
filters and dispatches every workflow, because it is an explicit request.

Before dispatching, verify the workflow exists on `tested_sha`
(`GET /contents/.github/workflows/{workflow}?ref={tested_sha}`). A PR that
deletes or renames it is evicted instead of producing a dangling attempt.

The response returns `workflow_run_id` (older GHES returns 204; fall back to
`GET /actions/runs?branch=<head_ref>&event=workflow_dispatch`). Verify
`run.head_sha == tested_sha`:

```
GET /repos/{o}/{r}/actions/runs/{run_id}
```

If it differs (author pushed between rebase and dispatch), cancel and restart.
If no run appears in 30 s, retry (≤3).

Checks are never reused across attempts, even when the head was already on the
tip: an old run may predate the current config, workflow, or base state.

GitHub does not show job checks produced by a `workflow_dispatch` in the pull
request's checks section. To keep them visible and clickable before the merge,
the bot publishes one commit status per reported check on the tested head.
Statuses use `target_url` for their Details link, so a click goes straight to
the original job (a third-party check run opens the GitHub check page first).
The status mirrors the name, state, and target URL of the real check. The gate
check's own `details_url` points at the dispatched run. Mirrors are refreshed
again after the attempt ends, so a non-required check that finishes after the
merge does not leave a stale `pending` status on the PR.

### 7.3 Wait

State `testing`. Wait for every applicable context to appear on `tested_sha`
and conclude `success`. The applicable set is the always-required
`ci.required_checks` plus the `required_checks` of each workflow whose `paths`
filter matched this attempt:

```
GET /repos/{o}/{r}/commits/{tested_sha}/check-runs
```

`workflow_run`/`check_run` webhooks wake the worker; the 45 s tick is the
fallback. Non-required checks are ignored.

### 7.4 Merge

State `merging`. Re-fetch the base ref and re-read the PR, then re-check I4:

```
git fetch origin "+refs/heads/$BASE:refs/remotes/origin/$BASE"
merge-base(base_tip, tested_sha) == base_tip
rev-list --min-parents=2 --count base_tip..tested_sha == 0
```

If the base moved, do not merge: restart the attempt, bounded by
`limits.max_attempts`.

Before merging, the bot completes the `anastome` check run on `tested_sha` with
`success` (it was `in_progress` while testing). The repository ruleset requires
that context, so GitHub itself refuses a manual merge of a head the bot did not
attest. A failed or requeued attempt completes the check as `failure`/`cancelled`
instead.

```
PUT /repos/{o}/{r}/pulls/{number}/merge
{ "merge_method": "merge", "sha": "<tested_sha>" }
```

- `200`: success.
- `409`: head moved; re-enqueue.
- `405`/`422`: re-read; conflict → evict, otherwise retry.
- Strict protection rejecting a stale base is I6 working; restart.

At config load the bot verifies `allow_merge_commit: true`; otherwise it refuses
the repo.

### 7.5 Audit

After the merge, using the local mirror:

```bash
test "$(git rev-list --parents -n1 "$M" | wc -w)" = 3   # M + 2 parents
test "$(git rev-parse "$M^1")" = "$B"                   # first parent = old tip
test "$(git merge-base "$B" "$M^2")" = "$B"             # side branch starts at B
```

A failure means an invariant was violated (admin push, stray bypass actor, bug).
Comment, log at `error`, increment `invariant_violations_total`. It cannot be
undone.

## 8. Commands

Four commands, parsed from `issue_comment.created`:

```
@anastome enqueue
@anastome run [--rebase]
@anastome status
@anastome depend #123 | none
```

- Prefix matching is case-insensitive. The comment must be on a PR
  (`issue.pull_request` present). Comments by `anastome[bot]` are ignored.
- Unknown command/arguments get a one-line help reply.
- Every command gets a reply comment (or an edit of the sticky comment when the
  result is state, not an action).

### 8.1 Permissions

Use GitHub's own roles, not a bespoke allow-list:

```
GET /repos/{owner}/{repo}/collaborators/{login}/permission
```

This endpoint requires **Metadata: read** for a GitHub App (already mandatory).
It returns the calculated highest role across repo/team/org/enterprise grants:
`permission` (`admin|write|read|none`, with maintain→write, triage→read) and
`role_name` (`admin|maintain|write|triage|read|custom`). Compare against
`role_name`; for a custom role, use its base `permission`.

| Command | Allowed |
|---|---|
| `enqueue` | `admin`, `maintain`, or `write` |
| `run` | `admin`, `maintain`, `write`, **or the PR author** |
| `run --rebase` | same as `run` |
| `status` | any repository collaborator (`read` or above), **or the PR author** |
| `depend #123` / `depend none` | `admin`, `maintain`, `write`, **or the PR author** |

- Cache the result per `(repo, user id)` for 10 minutes.
- `404` means no access: treat as `none`.
- API error: fail closed and reply that permissions could not be verified.
- Author is determined by `pull_request.user.login`; a same-repo PR author can
  already push to the branch, so allowing `run` is not an escalation.
- `enqueue` is idempotent. On a `failed` PR it resets `attempts` and re-enqueues
  (this is the retry mechanism). On a draft it replies "mark ready first".
- `run` and `run --rebase` are rejected while the PR is active
  (`rebasing|dispatching|testing|merging`): a second dispatch would cancel the
  queue's run through `concurrency`.
- `run` is rate-limited per PR by `commands.run_cooldown` (10 min); the reply
  carries the remaining time when throttled.
- A fork PR is accepted when the author enabled **Allow edits from
  maintainers** (`maintainer_can_modify`). The base installation's token is
  authorized to push to the PR branch of a direct user-owned fork by that
  grant; the App does not need to be installed on the fork. The bot fetches the
  fork head from `refs/pull/<n>/head`, force-pushes rebased commits to the fork
  branch, and creates a temporary `anastome-pr-<n>-<sha>` branch in the base
  repository for `workflow_dispatch`. Without maintainer edits, on an
  organization-owned fork, or on a fork of a fork, the push is not available
  and the PR is refused or reported as failed. If the push changes workflow
  files, the App also needs the `workflows: write` permission.
- `depend` requires the PR to target `base`; a stacked child that targets its
  parent branch must be retargeted manually first. `depend` does not enqueue
  either PR.

### 8.2 `run` semantics

- `run`: dispatch `ci.workflows` on the **current head**, no rebase, no queue
  state change. Informational: the landing attempt still dispatches a fresh run,
  so I3 holds.
- `run --rebase`: rebase onto the current base tip, force-push with lease, then
  dispatch. It is a preview of what the queue would test. It does not change
  queue state: an existing manual enqueue survives because the patch is
  unchanged. If the rebase conflicts, comment and do nothing.
- A queue dispatch cancels an in-flight user run through `concurrency`; that is
  expected.
- `run` is allowed on `candidate` and `excluded` PRs; it never adds a PR to the
  queue.
- If the PR closes while a user run is pending, the bot finishes the watch with
  `was interrupted by the PR closing` and removes the transient comment.
- User runs are ignored by the queue: the bot tracks only the run id returned by
  its own dispatch.

### 8.3 `status` semantics

`status` is informational and never changes queue state. It reports the stored
record for the PR: current state, queue position, enqueued-by, tested head and
base, dispatched run link, attempts, last error, and any tracked user run.

- It works on closed, merged, draft, fork, and wrong-base PRs too; the report
  explains why such a PR is not managed. The other commands stay restricted to
  open PRs on the configured base, and fork PRs need maintainer edits enabled.
- The PR number is always in the same repository, so the queue position is
  relative to other PRs targeting `base`.
- The reply is a normal comment, not a transient status comment, so later
  transitions do not delete it.
- An untracked PR gets a short "not tracked yet" reply instead of being ignored.

### 8.4 `depend` semantics

`@anastome depend #123` records that the current PR must not be attempted until
PR #123 is merged. It is an ordering constraint, not an approval: neither PR is
enqueued by the command.

- One direct dependency per PR; chains (`C -> B -> A`) are supported.
- The dependency must be an open PR targeting the same `base`; a fork PR also
  needs maintainer edits enabled.
- Reject self-dependencies and any edge that would close a cycle.
- If the dependency closes without merging, the waiting PR moves to `failed`
  with that reason. `depend #other` or `enqueue` can recover it.
- The queue walks entries in `enqueued_at` order and skips a blocked PR, so an
  independent PR behind it can still land.
- A dependency is satisfied only when GitHub reports it `merged`. The child is
  then rebased onto the new base; because a merge commit makes the old parent
  tip an ancestor of the base, only the child's own commits are replayed.
- A base advance can change the child's `patch-id` without changing its head.
  That is not an author push and must not void a manual enqueue; the reconciler
  refreshes `enqueued_patch_id` in that case.
- `@anastome depend none` clears the edge.

### 8.5 Dequeue

There is no `dequeue` command. To remove a queued PR:

- add a label in `enqueue.exclude_labels`, or
- close the PR.

Both are handled by the reconciler. A future `dequeue` command is a one-line
addition if needed.

## 9. CI ownership and migration

Users own CI. `ci.workflows` lists the workflow files the bot dispatches and
the contexts each one must produce; users add `workflow_dispatch:` to them.
`ci.required_checks` lists contexts that are always required, regardless of
path filters. Each workflow may carry a first-match-wins `paths` filter over the
PR's changed files; a workflow that does not match is not dispatched and its
`required_checks` do not gate the attempt.

At config load the bot:

- checks `GET /actions/workflows/{file}` exists and is `active`;
- fetches the file from the base branch and warns if `workflow_dispatch:` is
  missing;
- refuses the repo if the repository does not allow merge commits.

At dispatch time, `404`/`422` produces a comment naming the likely fix
(missing `workflow_dispatch`, disabled workflow, or wrong file name).

> **Important:** a job from a `pull_request` workflow reports on
> `refs/pull/N/merge`, not on the PR head. The bot queries the head SHA, so such
> a context cannot satisfy the workflow's `required_checks`. Required checks
> must come from a dispatched workflow (or another producer that reports on the
> head SHA).

Existing conditions after the trigger change:

| Existing condition | After `workflow_dispatch` |
|---|---|
| `concurrency` | Works. Keep `group: ${{ github.workflow }}-${{ github.ref }}`; each PR branch is its own group. |
| `timeout-minutes` | Works. Set `ci.timeout` above it. |
| `permissions` / `env` / secrets | Work. The run uses the branch's workflow file; only trusted PRs are queued. |
| `if: github.event_name == 'pull_request'` | Breaks. Use `workflow_dispatch` or drop the guard. |
| `github.event.pull_request.*` | `null`. Use `github.ref_name` / `github.sha`, or fetch the PR with `gh pr view`. |
| `paths` / `paths-ignore` | **Not evaluated by GitHub.** Move the filter to the workflow's `paths` in `.github/anastome.yml`; anastome dispatches only when it matches. |
| `environment` protection rules | Still apply; a required reviewer can stall the queue. |
| Branch filters (`branches:`) | Not applicable; the bot chooses which PRs to dispatch. |
| `push` trigger on PR branches | Fires on the bot's rebase, before the dispatch. Remove it, or let `concurrency` cancel the duplicate. A `push` check on the head SHA is still valid for `required_checks`. |
| Third-party checks on the head SHA | Fine; list them in `required_checks`. |

The bot does not re-implement concurrency, timeouts, or environment protections;
GitHub enforces those. It decides *when* to dispatch (queue position) and *what*
result to wait for.

## 10. Enforcement outside the bot

In the repository ruleset:

- Keep `strict_required_status_checks_policy = true`.
- Require the `anastome` check, pinned to the App:
  `{ context = "anastome"; integration_id = <app id>; }`. The `integration_id`
  is the App ID; without it, any check with that name would satisfy the rule.
- **Remove** `Mergify Merge Protections` and its bypass actor.
- Keep `deletion` and `non_fast_forward`.
- Do **not** add a `pull_request` review rule; there are no GitHub approvals in
  this design.

The `anastome` check is published as `success` only after the dispatched checks
pass on a head that is on the base tip and whose feature branch has no merge
commits. Because the ruleset requires that context, GitHub — not just the bot —
refuses a stale, untested, or non-linear head. No bypass actor is involved.

An independent `push: main` workflow (`examples/audit.example.yml`) re-checks I5,
so a violation is visible even if the bot is down. It is not a required check
and does not gate merges: it is a post-hoc tripwire, not a control.

## 11. Configuration

`.github/anastome.yml` on the base branch, re-read on base pushes and every 5
minutes (ETag cache). Unknown keys are a hard error.

The one exception is migration: if the default-branch config is missing or
invalid, anastome uses the config at a PR's head for that PR. This lets a PR
that changes the config schema run before the new file lands on the default
branch; the fallback is per PR and disappears as soon as the default-branch
config parses again.

```yaml
version: 1
base: main

enqueue:
  # These PR authors enter the queue without a command.
  auto_authors: [serephus, "dependabot[bot]"]
  # Adding any of these drops a queued PR; removing re-evaluates it.
  exclude_labels: [no-anastome, wip]

labels:
  # Advisory PR labels: <prefix>-queue, -checks, -failed, -merged.
  enabled: true
  prefix: anastome

# The queue is fixed to semi-linear: rebase the head onto the base tip, test
# it, then merge with a merge commit. There is no update/merge config.

# Identity used as the committer of rebased commits. Authors are preserved.
committer:
  name: anastome
  email: anastome@users.noreply.github.com

ci:
  # The user adds `workflow_dispatch:` to each of these.
  workflows:
    - file: dev.yml
      # Optional first-match-wins filter over changed files. `!` excludes; a
      # path that matches no rule is included, so an empty list always runs.
      # A list with no `!` rule can never exclude anything (logged as a
      # warning).
      paths:
        - '!docs/**'
      # Contexts that must be green when this workflow is dispatched.
      required_checks:
        - ubuntu-latest-x86_64-unknown-linux-gnu-stable
        - ubuntu-latest-x86_64-unknown-linux-gnu-nightly
        - Nix Build
  # Contexts that are always required, regardless of path filters.
  required_checks: []
  timeout: 1h

limits:
  max_attempts: 3      # infrastructure failures only
  max_queue: 20        # circuit breaker

commands:
  prefix: "@anastome"
  run_cooldown: 10m
  enqueue_roles: [admin, maintain, write]
  run_roles: [admin, maintain, write]   # the PR author is always allowed
```

`enqueue.auto_authors` matches `pull_request.user.login`, never a commit author.
Logins are compared case-insensitively; numeric ids are stored.

`limits.max_queue` stops auto-enqueueing new PRs above the cap (and says so),
while existing entries drain.

Invalid config keeps the last good value and comments on the affected PR. If no
default-branch value is usable, reconcile uses each PR head's config; a PR with
no config anywhere is left alone.

## 12. GitHub App

| Permission | Why |
|---|---|
| `contents: write` | fetch, force-push PR branches, merge |
| `pull_requests: write` | read PRs, merge |
| `issues: write` | PR comments (commands) and managed labels |
| `actions: write` | `workflow_dispatch`, read runs |
| `checks: write` | read check runs and publish the `anastome` gate |
| `metadata: read` | mandatory; also the collaborator-permission endpoint |

Events: `pull_request`, `workflow_run`, `check_run`, `push`, `issue_comment`,
`installation`, `installation_repositories`.

Installing the App on a repository is the grant; a valid
`.github/anastome.yml` is the per-repo opt-in. There is no repository list in
the service configuration: the bot discovers installations/repositories at
startup, on installation events, and as an hourly fallback. Discovery is not
part of the 45 s reconcile; listing every installation on every webhook burns
the installation rate limit. A repository without a config is left alone.

Webhook `POST /webhook`: HMAC-SHA256 over the raw body, constant-time compare,
dedupe on `X-GitHub-Delivery`, 25 MB body limit. The App is **not** a bypass
actor anywhere.

## 13. Dependabot

No special case. A Dependabot PR is an ordinary bot-authored PR: the App
rebases its head onto the base tip and force-pushes with lease, exactly like a
user PR. The installation token can push `dependabot/*`; the only thing it
cannot do is post `@dependabot rebase`, which is Dependabot's own command, and
the bot never needs it.

Dependabot PRs are normally in `enqueue.auto_authors`, so no command is needed.

## 14. Failure catalogue

| Condition | Class | Action |
|---|---|---|
| rebase conflict | author | comment + `anastome/failed`, stop |
| empty diff after rebase | author | comment, stop |
| author push mid-attempt | transient | cancel run; re-evaluate enqueue |
| lease rejected | transient | re-read head, restart |
| dispatch fails (403/404/422) | infra | retry ≤3, then comment with the workflow hint |
| run `head_sha` mismatch | transient | cancel run, restart |
| required check failed | author | comment with run link, stop |
| required check timeout | infra | retry ≤3, then evict |
| base moved after test | transient | re-rebase + re-test |
| merge 409 | transient | requeue |
| merge 405 conflict | author | evict |
| audit mismatch | invariant | alert, comment, no auto-fix |
| PR closed/merged elsewhere | terminal | drop |
| dependency closed without merging | policy | waiting PR → `failed`; comment |
| dependency edge creates a cycle | policy | reject, reply |
| exclude label added | policy | cancel run, clear `ACTIVE`, `excluded`; comment |
| exclude label removed | policy | `candidate`; auto-authors re-enqueue |
| permission API unavailable | policy | fail closed, reply |
| command from insufficient role | policy | reply with the required role |
| `run` while active | policy | reject, point at the queue |
| `run` cooldown | policy | reply with the remaining time |

Rules: check failures never auto-retry (use `@anastome enqueue` to retry, which
resets attempts); infrastructure failures consume `max_attempts`; an author push
resets them; every transition writes an `ATTEMPTS` row.

## 15. Recovery

On startup, per `(repo, base)`:

1. Any active state → `queued` (or `candidate` if policy no longer holds). If
   the PR is already merged, mark `merged`.
2. Clear `ACTIVE` entries that do not correspond to an active PR.
3. Re-read open PRs, config, base tip.
4. Verify `tested_sha` against the remote branch; a mismatch voids the attempt.
5. Run a full reconcile tick immediately.

The reconciler (45 s) re-derives policy and enqueue validity, moves PRs whose
exclude label was added to `excluded` (and restores them to `candidate` when it
is removed), re-reads config, repairs timeouts, and verifies the active attempt
still matches the remote head. Every side effect is idempotent (fetch, dispatch
guarded by SHA) or guarded (`--force-with-lease`, merge `sha`), so `kill -9`
converges.

A repository that is deleted and recreated, or an App installation that
changes, is adopted from the webhook payload (`repository.id`,
`installation.id`). Storage is keyed by repo id, so a recreation starts a fresh
record and the old one is orphaned. A repository that is missing at startup no
longer stops the process; it is resolved on an installation webhook or the next
hourly discovery pass.

A GitHub rate-limit rejection (`403`/`429` with a rate-limit message) pauses
discovery and reconciliation until the advertised reset. Without this, every
webhook and tick retries immediately, fills the log, and keeps the quota
exhausted.

Webhook events only set a dirty flag for a single reconciler task; a burst
collapses into one pass plus one more if events arrived while it was working.
The parsed config is cached in memory and the raw YAML/SHA is kept in `REPOS`.
A push to the repository's default branch invalidates the cache immediately;
`CONFIG_REFRESH` (5 min) is the fallback for a missed webhook. Together these
remove the per-event discovery and per-repository config GETs that previously
drained the installation quota.

## 16. Security

- Never checks out or executes PR code; git metadata operations only.
- Pushes only to PR branches whose PR is enqueued: same-repo branches, or fork
  branches whose author enabled maintainer edits. Temporary dispatch branches
  are created only in the base repository and deleted when the attempt ends.
- Installation token (1 h) only; refreshed per git operation; never in git
  config or logs.
- `LoadCredential` for the App key and webhook secret; no secrets in argv.
- systemd hardening (`DynamicUser`, `ProtectSystem=strict`, `ProtectHome`,
  `PrivateTmp`, `NoNewPrivileges`, `RestrictAddressFamilies`).
- redb file `0600`, owned by the service user; state directory `0700`.
- Command permissions come from the GitHub role API, fail closed.
- The dispatched workflow runs the PR's version of the workflow file. Only
  trusted PRs (auto-authors or a write-access enqueue) reach that point.
- The default-branch config governs the repo. The PR-head fallback only applies
  when that config is already missing or invalid, so a migration PR can run; it
  is not a way for a normal PR to rewrite its own gate.
- `enqueue` by someone else does not let a fork PR in unless the fork author
  enabled maintainer edits; the fork branch is rewritten only with that consent.

## 17. Repo layout

```
anastome/
├── Cargo.toml
├── flake.nix                 # crate2nix + rust-overlay, like nixit
├── nix/
│   └── module.nix            # services.anastome
├── docs/
│   ├── DESIGN.md
│   ├── SETUP.md
│   └── storage.md            # redb tables + record structs
├── examples/
│   ├── config.example.yml
│   ├── workflow.example.yml
│   └── audit.example.yml
├── assets/
│   └── github-app-manifest.json         # GitHub App permissions + events
├── README.md
└── src/
    ├── main.rs               # CLI + wiring
    ├── lib.rs
    ├── config.rs             # serde + validation
    ├── storage.rs            # redb tables, records, transitions
    ├── engine.rs             # reconcile + attempt state machine
    ├── policy.rs             # eligibility
    ├── commands.rs           # enqueue / run / status / depend parsing
    ├── git.rs                # mirror, worktree, rebase, patch-id
    ├── github.rs             # App auth, API, webhooks
    └── server.rs             # axum
```

Dependencies: `axum`, `tokio`, `octocrab`, `redb` (4.4), `redb-derive`
(0.2, matching redb 4.4; use a git/path dependency while it is young),
`serde`, `serde_json`, `serde_norway`, `hmac`, `sha2`, `hex`, `base64`,
`clap`, `tracing`, `tracing-subscriber`, `thiserror`, `anyhow`, `tempfile`.

## 18. Deployment

`flake.nix` exposes `packages.default` and `nixosModules.default`:

```nix
services.anastome = {
  enable = true;
  appId = 123456;
  privateKeyFile = config.age.secrets."anastome-app.pem".path;
  webhookSecretFile = config.age.secrets."anastome-webhook".path;
  nginx = {
    enable = true;
    hostName = "mq.example.com";
  };
};
```

The module creates the `anastome` user, `/var/lib/anastome`, the hardened
systemd unit, and optionally an nginx vhost. Secrets are `LoadCredential`s.

- redb at `/var/lib/anastome/anastome.redb`; mirrors under
  `/var/lib/anastome/repos/`.
- One global reconcile lock; `MemoryMax = 512M`.
- Backup: stop, copy `anastome.redb`, start.
- `GET /healthz`, `GET /version`. (`/queue` and `/metrics` are not implemented
  yet.)

## 19. Testing

- **Storage**: temp redb; concurrent transitions; `ACTIVE` guard; duplicate
  deliveries; format-version refusal.
- **Commands**: permission matrix (admin/maintain/write/read/none/author);
  `enqueue` idempotence; failed → enqueue retry; draft rejection; `run` while
  active; `--rebase`; cooldown; patch-id voiding on push; `status` formatting
  for every state.
- **Git**: up-to-date, behind, diverged, merged-main, conflict, empty, signed.
- **CI**: dispatch with/without `run_id`; `head_sha` mismatch; missing workflow;
  check timeout; checks on the wrong SHA.
- **Property**: random sequences of open/enqueue/run/push/rebase/check/merge;
  assert I3/I4/I5/I7 for every merge.
- **Crash**: kill at each state; reconcile converges without duplicate
  dispatches or double merges.
- **Shadow**: `dry_run: true` computes and comments but never pushes, dispatches,
  or merges.

## 20. Rollout

1. Sandbox repo (`serephus/anastome-sandbox`) with a 60-second check.
2. Merge the `workflow_dispatch` change to `main` on `anastome` first, then run
   in shadow mode for a week.
3. Cutover with `auto_authors: [serephus, dependabot[bot]]`; use
   `@anastome enqueue` for everything else.
4. Delete `.github/mergify.yml`; update `modules/nixit.nix` (drop Merge
   Protections and the bypass actor); keep the check name.
5. Rollback: stop the service, re-enable Mergify.

## 21. Open questions

- **Manual enqueue vs push**: assumed that a changed patch voids a manual
  enqueue and requires `@anastome enqueue` again. Confirm.
- **Draft enqueue**: assumed rejection ("mark ready first") rather than storing
  the intent.
- **`run --rebase` while active**: assumed rejection.
- **`maintain` role**: assumed allowed for both queue-changing commands.
- **`dequeue`**: not a command in v1 (three commands: `enqueue`, `run`,
  `status`). Exclude label or close.
- **More commands?** A `dequeue` command is easy to add later; `status` was
  added without changing the queue state machine.

## 22. Implementation status (v0.1)

Implemented:

- config parsing/validation (`src/config.rs`), policy (`src/policy.rs`),
  command parsing (`src/commands.rs`);
- redb storage with the `ACTIVE` guard, event dedupe, enqueue/exclude/attempt
  transitions (`src/storage.rs`);
- git mirror, worktree rebase, lease push, patch-id, linearity and merge audit
  (`src/git.rs`), with tests for patch-id stability, conflicts, and I5;
- GitHub App auth, token cache, collaborator permissions, PRs, dispatch, runs,
  check runs, merge, comments (`src/github.rs`);
- webhook HMAC verification, dedupe, command handling, the attempt state
  machine, auto-enqueue, enqueue/patch-id rules, `max_queue`, attempt limits,
  run cooldown, `run [--rebase]`, `status`, and managed state labels
  (`src/engine.rs`);
- axum server (`/webhook`, `/healthz`, `/version`) and bootstrap (`src/main.rs`).

Deviations from the target design:

- **One global reconcile lock** instead of one actor per `(repo, base)`.
  Repositories are processed serially; the state machine and `ACTIVE` guard
  still enforce I2.
- **No sticky comment editing.** Commands and failures create plain comments.
- **No incremental webhook pipeline.** Every non-command webhook requests a
  full reconcile, coalesced by a single worker, except anastome's own
  `labeled`/`unlabeled` events; the 45 s tick is the fallback.
- **No review/approval feature.** As specified, the enqueue command is the
  approval.
- **`run` has a cooldown but no outstanding-run cap.**
- **The post-merge audit logs/comments**; the independent
  `examples/audit.example.yml` workflow is recommended for a failing signal.
- **`--reset-state` is the only migration path** before 1.0.
