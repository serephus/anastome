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
     workflows: [ check.yml ]
     required_checks: [ check ]
   ```

   For a full example, see [config.example.yml](examples/config.example.yml).

3. **Make CI dispatchable.** Add a `workflow_dispatch` trigger in the workflow
   files you want anastome to enforce, and keep the job names equal to
   `ci.required_checks`. Remove any `pull_request` trigger: otherwise its checks
   can satisfy the ruleset and allow a manual merge before anastome queues the
   PR. See [workflow.example.yml](examples/workflow.example.yml).

   ```yaml
   on:
     workflow_dispatch:
   ```

4. **Keep your required checks.** In the default-branch ruleset, require the
   job names listed in `ci.required_checks` — the same checks you already use —
   and enable *Require branches to be up to date before merging*. The dispatched
   workflow reports them on the PR head SHA, so GitHub evaluates them normally.

   ```nix
   required_status_checks = [
     { context = "check"; }
   ];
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

anastome merges only a head it rebased onto the current tip, tested, and
verified has no merge commits. It does not publish a separate gate check; your
normal CI checks are the required status checks.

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

- Same-repository branches only; fork PRs are refused.
- One landing attempt at a time; no batching (v0.1).
- Each repository's CI workflows must be made dispatchable by hand; anastome
  never edits them.
- Before 1.0, `--reset-state` is the only migration path.

## License

[GLWT (Good Luck With That) Public License](LICENSE).
