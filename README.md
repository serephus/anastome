# anastome

A semi-linear merge queue for GitHub.

The following semi-linear git history is enforced by rebase the feature branch
to the tip of base branch, dispatch the CI on the rebased HEAD, merge it with a
merge commit if the CI passes. You can do the exact same thing with
[Mergify](https://mergify.com/) with one caveat: Mergify requires CI to be run
once to enqueue the PR, anastome can avoid that by let anastome dispatch the CI
and remove the original trigger.

```
M0 ─── M1 ─ M2
 \    /  \ /
  A──B    C
```

## Setup

Enabling anastome on a repository. The bot must already be running and installed
(see [Deployment](#deployment)).

1. **Install the GitHub App** on the repository. You can select only the
   repositories you want anastome to manage.

2. **Add `.github/anastome.yml`** on the default branch:

   ```yaml
   version: 1
   base: main
   enqueue:
     auto_authors: [ "dependabot[bot]" ]
     exclude_labels: [ wip ]
   committer:
     name: anastome
     email: anastome@users.noreply.github.com
   ci:
     workflows:
       - file: check.yml
         # Optional: skip dispatch when no changed file matches. First match
         # wins; `!` excludes. An empty list always dispatches.
         paths: [ '!docs/**' ]
         required_checks: [ check ]
   ```

   For a full example, see [config.example.yml](examples/config.example.yml).

3. **Make CI dispatchable.** Add a `workflow_dispatch` trigger in the workflow
   files you want anastome to enforce, and keep the job names equal to the
   workflow's `required_checks`. You may want to remove the original trigger as
   well if you want to avoid duplicate runs. GitHub does not apply `paths`
   filters to `workflow_dispatch`; use the `paths` key in
   `.github/anastome.yml` instead.
   See [workflow.example.yml](examples/workflow.example.yml).

   ```yaml
   on:
     workflow_dispatch:
   ```

   Optionally declare built-in `workflow_dispatch` inputs such as `title` or
   `commit_message` in the workflow; anastome sends them automatically; see
   [docs/SETUP.md](docs/SETUP.md).

4. **Require the gate.** In the default-branch ruleset, require the `anastome`
   check with *Require branches to be up to date before merging*, pinned to the
   App:

   ```nix
   { context = "anastome"; integration_id = <app id>; }
   ```

## Usage

For anyone opening PRs on a repository that already runs anastome.

If your login is in the repository's `enqueue.auto_authors`, opening a PR queues
it automatically. Otherwise, comment on the PR:

```
@anastome enqueue
```

| Command | Who can run it | What it does |
|---|---|---|
| `@anastome enqueue` | admin, maintain, or write | queue the PR for landing |
| `@anastome run` | those roles, or the PR author | run CI now, without queueing |
| `@anastome run --rebase` | those roles, or the PR author | rebase, push, then run CI |
| `@anastome depend #123` | those roles, or the PR author | wait for #123 to merge before this PR lands |
| `@anastome depend none` | those roles, or the PR author | clear the dependency |

A dependent PR must target the configured `base`; retarget a stacked child PR
from its parent branch to `base` before using `depend`. The dependency only
orders landings: it does not enqueue either PR. The child is skipped until
GitHub reports the dependency merged, then it is rebased and tested normally.
| `@anastome status` | any collaborator, or the PR author | report this PR's queue state |

The `anastome` check is the merge gate: it turns green only after CI passed on a
head that is rebased onto the tip and has no merge commits.

Queue state is mirrored into labels (`anastome-queue`, `anastome-checks`,
`anastome-failed`, `anastome-merged`) for filtering and at-a-glance status. The
prefix is configurable, and `labels.enabled: false` turns the sync off.

## Deployment

For the operator. Full walkthrough: [docs/SETUP.md](docs/SETUP.md).

1. **Create the GitHub App.** Use
   [manifest.json](assets/github-app-manifest.json) or create it manually, keep
   the **App ID** and the generated **private key**; choose a
   **webhook secret**. Point the webhook at `https://<host>/webhook`.

2. **Run the bot** — directly:

   ```console
   nix develop
   APP_ID=… APP_PRIVATE_KEY_FILE=… WEBHOOK_SECRET_FILE=… \
     cargo run -- --database ./anastome.redb
   ```

   Required: `APP_ID`, `APP_PRIVATE_KEY_FILE`/`APP_PRIVATE_KEY`,
   `WEBHOOK_SECRET_FILE`/`WEBHOOK_SECRET`.
   Optional: `DATABASE_PATH`, `GIT_ROOT`, `BIND`, `APP_SLUG`, `RUST_LOG`.

   or with the NixOS module:

   ```nix
   services.anastome = {
     enable = true;
     appId = 123456;
     privateKeyFile = config.age.secrets."anastome-app.pem".path;
     webhookSecretFile = config.age.secrets."anastome-webhook".path;
     nginx = { enable = true; hostName = "mq.example.com"; };
   };
   ```

3. **Smoke test.** `curl -fsS http://127.0.0.1:8080/healthz` should return `ok`.

   The post-merge audit is independent; You can run
   [audit.example.yml](examples/audit.example.yml) on `push: main` to catch
   possible rule breaks.

## Limitation

- Fork PRs are accepted only when the author enabled **Allow edits from
  maintainers** (or *Allow edits and access to secrets by maintainers*). For
  direct user-owned forks, the App's installation token for the upstream
  repository can push to the PR branch without installing the App on the fork.
  Organization-owned forks cannot grant maintainer edits, and GitHub does not
  grant App tokens access to multi-hop forks (forks of forks). If the App
  cannot write the fork, the PR is reported as failed.
- One landing attempt at a time; no batching (v0.1).
- Each repository's CI workflows must be made dispatchable by hand; anastome
  never edits them.
- Before 1.0, `--reset-state` is the only migration path.

## License

[GLWT (Good Luck With That) Public License](LICENSE).
