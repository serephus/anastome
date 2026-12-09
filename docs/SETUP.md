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
| Checks | Read |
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
gh api --method POST "app-manifests/$CODE/conversions" > /tmp/anastome-app.json
jq -r .id /tmp/anastome-app.json
jq -r .pem /tmp/anastome-app.json > /tmp/anastome-app.pem
jq -r .webhook_secret /tmp/anastome-app.json > /tmp/anastome-webhook.txt
```

`redirect_url` in the manifest points at the repository page, so the `code` is
in the address bar after GitHub redirects back. Exchange it within an hour.

## 2. Repository configuration

Add `.github/anastome.yml` on the default branch. Start from
`examples/config.example.yml`.

```yaml
version: 1
base: main
enqueue:
  auto_authors: [serephus, "dependabot[bot]"]
  exclude_labels: [no-anastome, wip]
ci:
  workflows: [dev.yml]
  required_checks:
    - ubuntu-latest-x86_64-unknown-linux-gnu-stable
    - ubuntu-latest-x86_64-unknown-linux-gnu-nightly
    - Nix Build
  timeout: 1h
```

Change the CI workflow to be dispatchable and remove the `pull_request`
trigger. Otherwise its checks can satisfy the ruleset and permit a manual merge
before the PR is queued:

```yaml
on:
  workflow_dispatch:
```

Keep the job names identical to `ci.required_checks`. See
`examples/workflow.example.yml`.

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

- Require the contexts listed in `ci.required_checks` — your normal CI checks.
  - Enable *Require branches to be up to date before merging*
    (`strict_required_status_checks_policy`). A base update does not rerun a
    check on an unchanged head; this rule makes GitHub refuse the merge until
    the head is updated (and therefore freshly tested).
- Keep `deletion` and `non_fast_forward`.
- **Do not add a bypass actor** for the App. It merges with satisfied rules.
- Remove `Mergify Merge Protections` and any Mergify bypass actor.
- Do not add a GitHub review requirement; enqueueing is the approval.

anastome does not publish its own required check. It re-fetches the base tip
and verifies linearity immediately before its own merge, so its merges satisfy
the invariant. A maintainer can still merge manually once the required checks
are green; keep the queue as the only merge path and rely on
`examples/audit.example.yml` to catch a manual merge that violated the shape.

The App needs **Checks: read** (to watch the dispatched checks). Changing an
existing App's permissions is UI-only; after changing it, approve the
permission change on the installation.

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
```

The run should appear on the rebased head; the merge should produce a merge
commit whose first parent is the previous tip and whose second parent is the
tested head. `git log --graph --first-parent` should show the ladder.

## Troubleshooting

| Symptom | Likely cause |
|---|---|
| `/webhook` returns 401 | webhook secret mismatch |
| dispatch 404/422 | workflow has no `workflow_dispatch`, or wrong file name |
| checks never satisfied | required check is produced by a `pull_request` workflow (reports on `refs/pull/N/merge`) |
| push denied on a Dependabot PR | a ruleset on `dependabot/*` is blocking the App; narrow the ruleset |
| queue stuck | `journalctl -u anastome`; a stale `ACTIVE` record is cleared on the next reconcile |
| repo deleted/recreated or App reinstalled | adopted from the next webhook; a repo missing at startup is retried on the tick |
| merge rejected, base moved | normal race; the PR is requeued and retested |
| history shape wrong after merge | check the ruleset for a bypass actor or an admin push; run `examples/audit.example.yml` |
