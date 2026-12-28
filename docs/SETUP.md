# Setting up anastome

This assumes a NixOS host, a public DNS name, and admin access to the GitHub
repository. The bot needs to be reachable over HTTPS for webhooks.

## 1. Create the GitHub App

`assets/github-app-manifest.json` is the source of truth for permissions and
events. You can create the App manually (recommended) or use the manifest flow.

### Manual

GitHub → Settings → Developer settings → GitHub Apps → **New GitHub App**.

- **Webhook URL:** `https://<host>/webhook`
- **Webhook secret:** generate one and keep it:
  `openssl rand -hex 32`
- **Public:** no
- **Repository permissions:**

| Permission | Access |
|---|---|
| Contents | Read and write |
| Pull requests | Read and write |
| Issues | Read and write |
| Actions | Read and write |
| Checks | Read and write |
| Commit statuses | Read and write |
| Metadata | Read |

- **Subscribe to events:** `pull_request`, `pull_request_review` is *not* used;
  enable `workflow_run`, `check_run`, `push`, `issue_comment`,
  `installation_repositories`.
- Create the App, then under **Credentials → Key pairs** click **New key**
  (older UI: General → Private keys → Generate a private key). It downloads a
  `.pem` once. Note the **App ID** and install the App on each repository.

Installing the App on a repository is the grant; the repository opts in with
`.github/anastome.yml` (section 2). The service does not take a repository
list.

If the name `anastome` is already taken (App names are global), choose another;
then set `services.anastome.appSlug` and `commands.prefix` in
`.github/anastome.yml` to match.

### App ID, private key, webhook secret

These are three different things:

- **App ID** — the numeric ID on the App's **General** page. Nothing secret.
- **Private key** — GitHub generates it. In the App's left sidebar go to
  **Credentials → Key pairs** and click **New key** (older UI: General →
  Private keys → Generate a private key). The `.pem` file is downloaded once;
  GitHub keeps only the public half. Paste the whole file (including the
  `BEGIN`/`END` lines) into `anastome-app-key.age`. It is what anastome uses to
  sign App JWTs.
- **Webhook secret** — GitHub does **not** generate this. You choose a random
  string, enter the exact same value in the App's webhook settings
  (**General → Webhook → Secret**, once the webhook is active) and in
  `anastome-webhook-secret.age`. It is only used to verify
  `X-Hub-Signature-256`.

Generate a webhook secret without installing anything:

```console
head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n'; echo
```

The bot trims trailing whitespace, so a newline added by your editor is fine,
but do not add spaces or change the value on one side only.

The OAuth **client secret** is a fourth thing and is not used.


### Manifest

The manifest file is what the GitHub "create from manifest" flow consumes. The
flow requires a browser POST to `https://github.com/settings/apps/new` with a
`manifest` field; edit the `hook_attributes.url` first. If you do not have a
small helper page, the manual path above is quicker.

The manifest flow **only creates a new App**. GitHub has no "apply manifest to
an existing App" operation and no REST endpoint for changing an App's
permissions, events, or key pairs: those are UI-only. To reuse an existing App,
use the manifest as a checklist and copy the permissions, events, webhook URL,
and key pair from it.

The manifest flow does generate and return both the private key (`pem`) and the
webhook secret when you exchange the temporary code, so it saves both manual
steps:

```console
umask 077
dir=$(mktemp -d)
gh api --method POST "app-manifests/$CODE/conversions" > "$dir/app.json"
jq -r .id "$dir/app.json"
jq -r .pem "$dir/app.json" > "$dir/app.pem"
jq -r .webhook_secret "$dir/app.json" > "$dir/webhook.txt"
# Move both files into your secret store, then:
rm -r "$dir"
```

The response is the only copy of the private key, and it contains the webhook
secret. Keep it in a private directory and delete it once the values are in
your encrypted secret store.

`redirect_url` in the manifest points at the repository page, so the `code` is
in the address bar after GitHub redirects back. Exchange it within an hour.

## 2. Repository configuration

Add `.github/anastome.yml` on the default branch. Start from
`examples/config.example.yml`.

If that file is missing or does not parse, anastome falls back to the config at
the head of the PR it is processing. That lets a PR migrate the config schema
before the new file is merged; it does not change the normal case, where the
default-branch config governs every PR.

```yaml
version: 1
base: main
enqueue:
  auto_authors: [serephus, "dependabot[bot]"]
  exclude_labels: [no-anastome, wip]
labels:
  enabled: true
  prefix: anastome
ci:
  workflows:
    - file: dev.yml
      # Optional: skip the dispatch when no changed file matches. First match
      # wins; `!` excludes. An empty list always dispatches.
      paths:
        - '!docs/**'
      required_checks:
        - ubuntu-latest-x86_64-unknown-linux-gnu-stable
        - ubuntu-latest-x86_64-unknown-linux-gnu-nightly
        - Nix Build
  # Always required, regardless of path filters.
  required_checks: []
  timeout: 1h
```

Change the CI workflow to be dispatchable and remove the `pull_request`
trigger, or CI will run before the PR is queued:

```yaml
on:
  workflow_dispatch:
```

Keep the job names identical to the workflow's `required_checks`. See
`examples/workflow.example.yml`. GitHub does not evaluate `paths` for
`workflow_dispatch`, so put path filters in `.github/anastome.yml`.

GitHub has no API to set an Actions run's display name at dispatch time; it
must come from a top-level `run-name:` in the workflow. To name runs after the
PR title, declare the built-in `title` input and use `run-name:`. Anastome
detects declared inputs at the tested commit and sends their values
automatically, with no `.github/anastome.yml` config:

```yaml
# .github/workflows/dev.yml
on:
  workflow_dispatch:
    inputs:
      title:
        type: string

run-name: "${{ inputs.title || 'Development' }}"
```

Built-in inputs are `title`, `commit_message`, `commit_subject`, `number`,
`head_ref`, `head_sha`, and `author`. Only inputs declared by the workflow are
sent, so GitHub will not reject the dispatch. Manual dispatches without a
`title` keep the fallback from `run-name`.

## 3. NixOS

The flake exports `nixosModules.default`:

```nix
{
  inputs.anastome.url = "path:/home/serephus/dev/rust/anastome";
  # or github:serephus/anastome

  outputs = { self, nixpkgs, anastome, ... }: {
    nixosConfigurations.host = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        anastome.nixosModules.default
        {
          services.anastome = {
            enable = true;
            appId = 123456;
            privateKeyFile = config.age.secrets."anastome-app.pem".path;
            webhookSecretFile = config.age.secrets."anastome-webhook".path;
            nginx = {
              enable = true;
              hostName = "mq.example.com";
            };
            # environment.RUST_LOG = "anastome=debug";
          };
        }
      ];
    };
  };
}
```

The module creates an `anastome` system user, `/var/lib/anastome`, the systemd
unit, and (optionally) an nginx vhost. Secrets are passed via `LoadCredential`,
not the Nix store.

DNS: point the host name at the machine. With `nginx.enableACME = true`, nginx
obtains the certificate (set `security.acme.defaults.email`); otherwise
terminate TLS at your edge. Open 80/443 if nginx runs on this host. The bot
itself binds `127.0.0.1:8080`.

## 4. Repository ruleset

- Require the `anastome` check, pinned to the App:
  `{ context = "anastome"; integration_id = <app id>; }`.
  - Enable *Require branches to be up to date before merging*
    (`strict_required_status_checks_policy`).
  - `integration_id` is the App ID (`appId`), not the installation ID. Without
    it, any app or workflow that reports a check with that name would satisfy
    the rule.
  - The bot publishes this check as `success` only after the dispatched checks
    pass on a head that is on the base tip and whose feature branch has no
    merge commits. A manual merge of an untested head is therefore blocked.
- Keep `deletion` and `non_fast_forward`.
- **Do not add a bypass actor** for the App. It merges with satisfied rules.
- Remove `Mergify Merge Protections` and any Mergify bypass actor.
- Do not add a GitHub review requirement; enqueueing is the approval.

The App needs **Checks: write** for the gate and **Commit statuses: write** to
mirror the dispatched jobs onto the pull request. Changing an existing App's
permissions is UI-only; after adding them, approve the permission change on the
installation.

## 5. Smoke test

```console
systemctl status anastome
curl -fsS http://127.0.0.1:8080/healthz
journalctl -u anastome -f
```

On a test PR:

```
@anastome run --rebase
@anastome enqueue
@anastome status
```

The run should appear on the rebased head; the merge should produce a merge
commit whose first parent is the previous tip and whose second parent is the
tested head. `git log --graph --first-parent` should show the ladder.

## Troubleshooting

The daemon logs the full error chain and tags API failures with the HTTP
status. Every repository warning also carries `repo`, `installation`, and
(when applicable) `pr`, so `journalctl -u anastome` is usually enough to tell
which grant or object failed. Set `RUST_LOG=anastome=debug` to also see
repositories that have no usable `.github/anastome.yml`. Keep the filter scoped
to `anastome`; a global `trace` level can make HTTP dependencies log request
details.

| Symptom | Likely cause |
|---|---|
| `/webhook` returns 401 | webhook secret mismatch; the log says `signature mismatch` or which header is missing |
| `GitHub API error (HTTP 401): Bad credentials` | the App ID/private key pair is wrong, expired, or the key was rotated; update `APP_PRIVATE_KEY_FILE` |
| `GitHub API error (HTTP 403): Resource not accessible by integration` | the installation lacks a permission the App requests, is suspended, or the repository is outside the installation; approve the permission update/reinstall the App |
| `GitHub API error (HTTP 404)` while listing installation repositories | the App is not installed on that repository/account, or the installation ID is stale |
| `GitHub API error (HTTP 429)`, or 403 with `rate limit resets at ...` | API rate limit; wait for the reset or reduce the number of managed repositories/commands |
| dispatch 404/422 | workflow has no `workflow_dispatch`, or wrong file name; the command reply repeats this hint |
| checks never satisfied | required check is produced by a `pull_request` workflow (reports on `refs/pull/N/merge`), or a check is in the always-required `ci.required_checks` while its workflow was skipped by `paths` |
| push denied on a Dependabot PR | a ruleset on `dependabot/*` is blocking the App; narrow the ruleset |
| push denied on a fork PR | the author did not enable *Allow edits from maintainers*, the fork is organization-owned or a fork of a fork, or the PR changes `.github/workflows/` without the App's `Workflows: write` permission |
| queue stuck | `journalctl -u anastome`; a stale `ACTIVE` record is cleared on the next reconcile |
| repo deleted/recreated or App reinstalled | adopted from the next webhook; a repo missing at startup is retried on the tick |
| merge rejected, base moved | normal race; the PR is requeued and retested |
| history shape wrong after merge | check the ruleset for a bypass actor or an admin push; run `examples/audit.example.yml` |
