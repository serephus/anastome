use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::warn;

use crate::config::CommitterConfig;
use crate::github::redact_secrets;

/// Backoff delays between attempts for transient git transport failures.
const GIT_RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];

pub struct Git {
    root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebaseOutcome {
    /// The head was already based exactly on the base tip and linear.
    UpToDate,
    /// The head was rewritten; push this SHA with a lease.
    Rewritten(String),
    /// The rebase would produce no commits.
    Empty,
    /// The rebase conflicted.
    Conflict,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeAudit {
    pub first_parent: String,
    pub second_parent: String,
}

impl Git {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(root.join("tmp"))
            .with_context(|| format!("create git root {}", root.display()))?;
        Ok(Self { root })
    }

    pub fn mirror_path(&self, owner: &str, name: &str) -> PathBuf {
        self.root
            .join("repos")
            .join(owner)
            .join(format!("{name}.git"))
    }

    pub async fn ensure_mirror(&self, owner: &str, name: &str, token: &str) -> Result<PathBuf> {
        let path = self.mirror_path(owner, name);
        if path.join("HEAD").exists() {
            return Ok(path);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let url = format!("https://github.com/{owner}/{name}.git");
        let mut cmd = Command::new("git");
        cmd.args(["clone", "--bare", "--no-single-branch"])
            .arg(&url)
            .arg(&path)
            .env("GIT_TERMINAL_PROMPT", "0");
        auth_env(&mut cmd, token);
        run(cmd)
            .await
            .with_context(|| format!("clone {url} into {}", path.display()))?;
        Ok(path)
    }

    pub async fn fetch(&self, mirror: &Path, token: &str) -> Result<()> {
        self.retry_remote(|| async {
            self.remote(mirror, token)
                .args([
                    "fetch",
                    "--prune",
                    "origin",
                    "+refs/heads/*:refs/remotes/origin/*",
                ])
                .status()
                .await
        })
        .await
        .context("fetch origin")
    }

    /// Fetch the head of one pull request from the base repository's
    /// `refs/pull/<number>/head`. This also works for fork PRs, whose head
    /// commit is exposed there even when the App has no access to the fork.
    pub async fn fetch_pull_head(&self, mirror: &Path, token: &str, number: u64) -> Result<()> {
        let refspec = format!("+refs/pull/{number}/head:refs/remotes/origin/pull/{number}/head");
        self.retry_remote(|| {
            let refspec = refspec.as_str();
            async move {
                self.remote(mirror, token)
                    .args(["fetch", "--no-tags", "origin", refspec])
                    .status()
                    .await
            }
        })
        .await
        .with_context(|| format!("fetch pull request #{number} head"))
    }

    pub async fn has_commit(&self, mirror: &Path, sha: &str) -> Result<bool> {
        let output = self
            .local(mirror)
            .args(["cat-file", "-e", &format!("{sha}^{{commit}}")])
            .out()
            .await?;
        Ok(output.status.success())
    }

    /// Full commit message (subject and body), trimmed of surrounding
    /// whitespace.
    pub async fn commit_message(&self, mirror: &Path, sha: &str) -> Result<String> {
        self.local(mirror)
            .args(["log", "-1", "--format=%B", sha])
            .str()
            .await
            .with_context(|| format!("read commit message of {sha}"))
    }

    /// Contents of a file at a commit, e.g. a workflow from the tested head.
    pub async fn file_at(&self, mirror: &Path, sha: &str, path: &str) -> Result<String> {
        self.local(mirror)
            .args(["show", &format!("{sha}:{path}")])
            .str()
            .await
            .with_context(|| format!("read {path} at {sha}"))
    }

    pub async fn remote_tip(&self, mirror: &Path, base: &str) -> Result<String> {
        self.local(mirror)
            .args(["rev-parse", &format!("refs/remotes/origin/{base}")])
            .str()
            .await
            .with_context(|| format!("resolve origin/{base}"))
    }

    pub async fn merge_base(&self, mirror: &Path, a: &str, b: &str) -> Result<String> {
        self.local(mirror).args(["merge-base", a, b]).str().await
    }

    /// Rebase `head` onto `base_oid` in a throwaway worktree.
    pub async fn rebase_onto(
        &self,
        mirror: &Path,
        head: &str,
        base_oid: &str,
        committer: &CommitterConfig,
    ) -> Result<RebaseOutcome> {
        let tmp = tempfile::Builder::new()
            .prefix("anastome-")
            .tempdir_in(self.root.join("tmp"))?;
        let worktree = tmp.path().to_owned();

        let add = self
            .local(mirror)
            .args(["worktree", "add", "--detach"])
            .arg(&worktree)
            .arg(head)
            .status()
            .await
            .with_context(|| format!("create worktree for {head}"));
        if let Err(err) = add {
            let _ = self.remove_worktree(mirror, &worktree).await;
            return Err(err);
        }

        let result = self.rebase_in(&worktree, head, base_oid, committer).await;
        let _ = self.remove_worktree(mirror, &worktree).await;
        result
    }

    async fn rebase_in(
        &self,
        worktree: &Path,
        head: &str,
        base_oid: &str,
        committer: &CommitterConfig,
    ) -> Result<RebaseOutcome> {
        let Ok(merge_base) = self
            .local(worktree)
            .args(["merge-base", base_oid, head])
            .str()
            .await
        else {
            return Ok(RebaseOutcome::Conflict);
        };

        let rebase = self
            .local(worktree)
            .args(["rebase", "--onto", base_oid, &merge_base])
            .env("GIT_COMMITTER_NAME", &committer.name)
            .env("GIT_COMMITTER_EMAIL", &committer.email)
            .out()
            .await?;
        if !rebase.status.success() {
            warn!(
                stderr = %redact_secrets(&String::from_utf8_lossy(&rebase.stderr)),
                "git rebase failed"
            );
            return Ok(RebaseOutcome::Conflict);
        }

        let new_head = self
            .local(worktree)
            .args(["rev-parse", "HEAD"])
            .str()
            .await?;
        let count = self
            .local(worktree)
            .args(["rev-list", "--count", &format!("{base_oid}..HEAD")])
            .str()
            .await?;
        if count == "0" {
            return Ok(RebaseOutcome::Empty);
        }
        if new_head == head {
            Ok(RebaseOutcome::UpToDate)
        } else {
            Ok(RebaseOutcome::Rewritten(new_head))
        }
    }

    pub async fn push_lease(
        &self,
        mirror: &Path,
        token: &str,
        branch: &str,
        expected: &str,
        new_sha: &str,
    ) -> Result<()> {
        self.push_lease_to(mirror, token, "origin", branch, expected, new_sha)
            .await
    }

    /// Force-push with lease to an explicit remote (`origin` or a URL). Used
    /// for fork branches, whose remote is not the base repository mirror.
    pub async fn push_lease_to(
        &self,
        mirror: &Path,
        token: &str,
        remote: &str,
        branch: &str,
        expected: &str,
        new_sha: &str,
    ) -> Result<()> {
        if new_sha == expected {
            return Ok(());
        }
        let lease = format!("--force-with-lease=refs/heads/{branch}:{expected}");
        let refspec = format!("{new_sha}:refs/heads/{branch}");
        self.retry_remote(|| {
            let lease = lease.as_str();
            let refspec = refspec.as_str();
            async move {
                self.remote(mirror, token)
                    .args(["push", lease, remote, refspec])
                    .status()
                    .await
            }
        })
        .await
        .with_context(|| format!("push {new_sha} to {remote} {branch}"))
    }

    /// Create or move an internal branch in the base repository to `sha`.
    pub async fn push_branch_force(
        &self,
        mirror: &Path,
        token: &str,
        branch: &str,
        sha: &str,
    ) -> Result<()> {
        let refspec = format!("+{sha}:refs/heads/{branch}");
        self.retry_remote(|| {
            let refspec = refspec.as_str();
            async move {
                self.remote(mirror, token)
                    .args(["push", "origin", refspec])
                    .status()
                    .await
            }
        })
        .await
        .with_context(|| format!("create dispatch branch {branch} at {sha}"))
    }

    /// Stable identity of the diff introduced by the PR.
    pub async fn patch_id(&self, mirror: &Path, base_oid: &str, head: &str) -> Result<String> {
        let merge_base = self.merge_base(mirror, base_oid, head).await?;
        let diff = self
            .local(mirror)
            .args(["diff", &merge_base, head])
            .out()
            .await?;
        if !diff.status.success() {
            bail!("git diff failed: {}", String::from_utf8_lossy(&diff.stderr));
        }
        if diff.stdout.is_empty() {
            bail!("PR has an empty diff");
        }

        let mut child = Command::new("git")
            .args(["patch-id", "--stable"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawn git patch-id")?;
        child
            .stdin
            .take()
            .context("git patch-id stdin")?
            .write_all(&diff.stdout)
            .await?;
        let out = child.wait_with_output().await?;
        if !out.status.success() {
            bail!(
                "git patch-id failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let id = text.split_whitespace().next().unwrap_or_default();
        if id.is_empty() {
            bail!("git patch-id returned no id");
        }
        Ok(id.to_owned())
    }

    /// Paths changed by the PR, relative to its merge base. Renames are
    /// reported as a deletion plus an addition, so both sides count.
    pub async fn changed_paths(
        &self,
        mirror: &Path,
        base_oid: &str,
        head: &str,
    ) -> Result<Vec<String>> {
        let output = self
            .local(mirror)
            .args([
                "diff",
                "--name-only",
                "-z",
                "--no-renames",
                &format!("{base_oid}...{head}"),
            ])
            .out()
            .await?;
        if !output.status.success() {
            bail!(
                "git diff --name-only failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect())
    }

    pub async fn is_linear(&self, mirror: &Path, base_oid: &str, head: &str) -> Result<bool> {
        let count = self
            .local(mirror)
            .args([
                "rev-list",
                "--min-parents=2",
                "--count",
                &format!("{base_oid}..{head}"),
            ])
            .str()
            .await?;
        Ok(count == "0")
    }

    /// I5: the merge commit has two parents, the first is the old tip, and the
    /// second is based exactly on it.
    pub async fn audit_merge(
        &self,
        mirror: &Path,
        merge: &str,
        base_oid: &str,
    ) -> Result<MergeAudit> {
        let line = self
            .local(mirror)
            .args(["rev-list", "--parents", "-n1", merge])
            .str()
            .await?;
        let mut fields = line.split_whitespace();
        let _commit = fields.next();
        let first = fields.next().context("merge commit has no parents")?;
        let second = fields.next().context("merge commit has one parent")?;
        if fields.next().is_some() {
            bail!("merge commit has more than two parents");
        }
        if first != base_oid {
            bail!("merge first parent {first} != previous tip {base_oid}");
        }
        let base = self.merge_base(mirror, base_oid, second).await?;
        if base != base_oid {
            bail!("merge second parent {second} is based on {base}, not {base_oid}");
        }
        Ok(MergeAudit {
            first_parent: first.to_owned(),
            second_parent: second.to_owned(),
        })
    }

    async fn retry_remote<F, Fut>(&self, mut op: F) -> Result<()>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let mut retries = 0;
        loop {
            match op().await {
                Ok(()) => return Ok(()),
                Err(err) if retries < GIT_RETRY_DELAYS.len() && is_transient_git_error(&err) => {
                    let delay = GIT_RETRY_DELAYS[retries];
                    retries += 1;
                    warn!(
                        attempt = retries,
                        delay_ms = delay.as_millis() as u64,
                        error = %redact_secrets(&format!("{err:#}")),
                        "transient git network failure; retrying"
                    );
                    tokio::time::sleep(delay).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn local(&self, cwd: &Path) -> GitCmd {
        let mut cmd = Command::new("git");
        cmd.current_dir(cwd)
            .kill_on_drop(true)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        GitCmd { cmd }
    }

    fn remote(&self, cwd: &Path, token: &str) -> GitCmd {
        let mut cmd = Command::new("git");
        cmd.current_dir(cwd)
            .kill_on_drop(true)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        auth_env(&mut cmd, token);
        GitCmd { cmd }
    }

    async fn remove_worktree(&self, mirror: &Path, worktree: &Path) -> Result<()> {
        // A failed `git worktree add` creates the temporary directory first
        // but no linked worktree; do not warn that it is not a worktree.
        if worktree.join(".git").exists()
            && let Ok(output) = self
                .local(mirror)
                .args(["worktree", "remove", "--force"])
                .arg(worktree)
                .out()
                .await
            && !output.status.success()
        {
            warn!(
                worktree = %worktree.display(),
                stderr = %redact_secrets(&String::from_utf8_lossy(&output.stderr)),
                "cannot remove worktree"
            );
        }
        if let Ok(output) = self.local(mirror).args(["worktree", "prune"]).out().await
            && !output.status.success()
        {
            warn!(
                worktree = %worktree.display(),
                stderr = %redact_secrets(&String::from_utf8_lossy(&output.stderr)),
                "cannot prune worktrees"
            );
        }
        Ok(())
    }
}

struct GitCmd {
    cmd: Command,
}

impl GitCmd {
    fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        self.cmd.args(args);
        self
    }

    fn arg(&mut self, arg: impl AsRef<std::ffi::OsStr>) -> &mut Self {
        self.cmd.arg(arg);
        self
    }

    fn env(
        &mut self,
        key: impl AsRef<std::ffi::OsStr>,
        value: impl AsRef<std::ffi::OsStr>,
    ) -> &mut Self {
        self.cmd.env(key, value);
        self
    }

    async fn out(&mut self) -> Result<std::process::Output> {
        match tokio::time::timeout(Duration::from_secs(120), self.cmd.output()).await {
            Ok(output) => output.context("spawn git"),
            Err(_) => bail!("git timed out after 120s"),
        }
    }

    async fn str(&mut self) -> Result<String> {
        let output = self.out().await?;
        if !output.status.success() {
            bail!(
                "git failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    async fn status(&mut self) -> Result<()> {
        let output = self.out().await?;
        if !output.status.success() {
            bail!(
                "git failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }
}

async fn run(mut cmd: Command) -> Result<String> {
    let output = match tokio::time::timeout(Duration::from_secs(120), cmd.output()).await {
        Ok(output) => output.context("spawn git")?,
        Err(_) => bail!("git timed out after 120s"),
    };
    if !output.status.success() {
        bail!(
            "git failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Whether a git failure is a transient transport/GitHub error worth retrying.
/// Authentication, missing refs, rejected pushes, and local errors are not.
fn is_transient_git_error(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}").to_ascii_lowercase();
    [
        "tls connect error",
        "unexpected eof while reading",
        "ssl routines",
        "connection reset by peer",
        "recv failure",
        "remote end hung up unexpectedly",
        "early eof",
        "rpc failed; http 5",
        "returned error: 500",
        "returned error: 502",
        "returned error: 503",
        "returned error: 504",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// Pass the installation token as an environment-only git config entry.
///
/// `git -c http.extraheader=...` would put the credential in the process
/// argument list, which is visible to other local users. `GIT_CONFIG_*` is
/// inherited by git's remote helpers without exposing it in `ps`.
fn auth_env(cmd: &mut Command, token: &str) {
    cmd.env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "http.extraheader")
        .env("GIT_CONFIG_VALUE_0", auth_header(token));
}

fn auth_header(token: &str) -> String {
    let raw = format!("x-access-token:{token}");
    let encoded = base64::engine::general_purpose::STANDARD.encode(raw);
    format!("AUTHORIZATION: basic {encoded}")
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command as StdCommand;

    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = StdCommand::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn init(dir: &Path) {
        git(dir, &["init", "-q", "-b", "main"]);
        git(dir, &["config", "user.name", "test"]);
        git(dir, &["config", "user.email", "test@example.com"]);
    }

    fn commit(dir: &Path, file: &str, content: &str, message: &str) -> String {
        let path = dir.join(file);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
        git(dir, &["add", file]);
        git(dir, &["commit", "-q", "-m", message]);
        git(dir, &["rev-parse", "HEAD"])
    }

    #[test]
    fn classifies_transient_git_network_errors() {
        let tls = anyhow::anyhow!(
            "git failed (exit status: 128): fatal: unable to access \
             'https://github.com/owner/repo.git/': TLS connect error: \
             error:0A000126:SSL routines::unexpected eof while reading"
        );
        assert!(is_transient_git_error(&tls));

        let unavailable = anyhow::anyhow!(
            "git failed (exit status: 128): fatal: unable to access \
             'https://github.com/owner/repo.git/': The requested URL returned error: 503"
        );
        assert!(is_transient_git_error(&unavailable));

        assert!(!is_transient_git_error(&anyhow::anyhow!(
            "fatal: Authentication failed for 'https://github.com/owner/repo.git/'"
        )));
        assert!(!is_transient_git_error(&anyhow::anyhow!(
            "git failed (exit status: 128): fatal: Not a valid commit name abc"
        )));
        assert!(!is_transient_git_error(&anyhow::anyhow!(
            "error: src refspec origin does not match any"
        )));
    }

    #[test]
    fn auth_header_keeps_long_tokens_intact() {
        let token = format!("ghs_{}", "a".repeat(516));
        let header = auth_header(&token);
        let encoded = header
            .strip_prefix("AUTHORIZATION: basic ")
            .expect("basic auth header");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("base64");
        assert_eq!(
            String::from_utf8(decoded).unwrap(),
            format!("x-access-token:{token}")
        );
    }

    #[tokio::test]
    async fn patch_id_survives_rebase() {
        let repo = tempfile::tempdir().unwrap();
        init(repo.path());
        let a = commit(repo.path(), "a", "a", "A");
        let b = commit(repo.path(), "b", "b", "B");
        git(repo.path(), &["checkout", "-q", "-b", "feature", &a]);
        let c = commit(repo.path(), "c", "c", "C");
        git(repo.path(), &["checkout", "-q", "main"]);

        let git_root = tempfile::tempdir().unwrap();
        let bot = Git::new(git_root.path()).unwrap();
        let before = bot.patch_id(repo.path(), &a, &c).await.unwrap();
        let outcome = bot
            .rebase_onto(repo.path(), &c, &b, &CommitterConfig::default())
            .await
            .unwrap();
        let RebaseOutcome::Rewritten(c2) = outcome else {
            panic!("expected rewrite, got {outcome:?}");
        };
        let after = bot.patch_id(repo.path(), &b, &c2).await.unwrap();
        assert_eq!(before, after);
        assert!(bot.is_linear(repo.path(), &b, &c2).await.unwrap());
    }

    #[tokio::test]
    async fn pushes_dispatch_branch_and_force_lease_to_explicit_remote() {
        let source = tempfile::tempdir().unwrap();
        init(source.path());
        let base = commit(source.path(), "base", "base", "base");
        let head = commit(source.path(), "change", "change", "change");

        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "--bare", "-q"]);
        git(
            source.path(),
            &[
                "push",
                "-q",
                remote.path().to_str().unwrap(),
                "main:refs/heads/main",
            ],
        );
        git(
            source.path(),
            &[
                "push",
                "-q",
                remote.path().to_str().unwrap(),
                &format!("{base}:refs/heads/feature"),
            ],
        );

        let git_root = tempfile::tempdir().unwrap();
        let bot = Git::new(git_root.path()).unwrap();
        let mirror = git_root.path().join("mirror.git");
        git(
            git_root.path(),
            &[
                "clone",
                "-q",
                "--bare",
                remote.path().to_str().unwrap(),
                mirror.to_str().unwrap(),
            ],
        );

        bot.push_branch_force(&mirror, "", "anastome-pr-1-test", &head)
            .await
            .unwrap();
        assert_eq!(
            git(
                remote.path(),
                &["rev-parse", "refs/heads/anastome-pr-1-test"]
            ),
            head
        );

        bot.push_lease_to(
            &mirror,
            "",
            remote.path().to_str().unwrap(),
            "feature",
            &base,
            &head,
        )
        .await
        .unwrap();
        assert_eq!(
            git(remote.path(), &["rev-parse", "refs/heads/feature"]),
            head
        );
    }

    #[tokio::test]
    async fn detects_conflict() {
        let repo = tempfile::tempdir().unwrap();
        init(repo.path());
        let a = commit(repo.path(), "a", "base", "A");
        git(repo.path(), &["checkout", "-q", "-b", "feature", &a]);
        commit(repo.path(), "a", "feature", "F");
        git(repo.path(), &["checkout", "-q", "main"]);
        let b = commit(repo.path(), "a", "main", "M");

        let git_root = tempfile::tempdir().unwrap();
        let bot = Git::new(git_root.path()).unwrap();
        let head = git(repo.path(), &["rev-parse", "feature"]);
        let outcome = bot
            .rebase_onto(repo.path(), &head, &b, &CommitterConfig::default())
            .await
            .unwrap();
        assert_eq!(outcome, RebaseOutcome::Conflict);
    }

    #[tokio::test]
    async fn changed_paths_follow_the_branch_diff() {
        let repo = tempfile::tempdir().unwrap();
        init(repo.path());
        commit(repo.path(), "a.txt", "a", "A");
        let base = commit(repo.path(), "keep.txt", "keep", "keep");
        git(repo.path(), &["checkout", "-q", "-b", "feature", &base]);

        git(repo.path(), &["mv", "a.txt", "b.txt"]);
        commit(repo.path(), "src/main.rs", "x", "add");
        std::fs::remove_file(repo.path().join("keep.txt")).unwrap();
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-q", "-m", "delete"]);
        let head = git(repo.path(), &["rev-parse", "HEAD"]);
        git(repo.path(), &["checkout", "-q", "main"]);

        let git_root = tempfile::tempdir().unwrap();
        let bot = Git::new(git_root.path()).unwrap();
        let paths = bot.changed_paths(repo.path(), &base, &head).await.unwrap();

        assert!(paths.contains(&"a.txt".to_owned()));
        assert!(paths.contains(&"b.txt".to_owned()));
        assert!(paths.contains(&"keep.txt".to_owned()));
        assert!(paths.contains(&"src/main.rs".to_owned()));
    }

    #[tokio::test]
    async fn audit_accepts_semi_linear_merge() {
        let repo = tempfile::tempdir().unwrap();
        init(repo.path());
        let a = commit(repo.path(), "a", "a", "A");
        let b = commit(repo.path(), "b", "b", "B");
        git(repo.path(), &["checkout", "-q", "-b", "feature", &a]);
        let c = commit(repo.path(), "c", "c", "C");
        git(repo.path(), &["checkout", "-q", "main"]);

        let git_root = tempfile::tempdir().unwrap();
        let bot = Git::new(git_root.path()).unwrap();
        let RebaseOutcome::Rewritten(c2) = bot
            .rebase_onto(repo.path(), &c, &b, &CommitterConfig::default())
            .await
            .unwrap()
        else {
            panic!("expected rewrite");
        };
        git(repo.path(), &["merge", "-q", "--no-ff", "-m", "merge", &c2]);
        let merge = git(repo.path(), &["rev-parse", "HEAD"]);
        let audit = bot.audit_merge(repo.path(), &merge, &b).await.unwrap();
        assert_eq!(audit.first_parent, b);
        assert_eq!(audit.second_parent, c2);

        // A normal (non-rebased) merge violates I5.
        git(repo.path(), &["reset", "-q", "--hard", &b]);
        git(repo.path(), &["merge", "-q", "--no-ff", "-m", "merge", &c]);
        let bad = git(repo.path(), &["rev-parse", "HEAD"]);
        assert!(bot.audit_merge(repo.path(), &bad, &b).await.is_err());
    }
}
