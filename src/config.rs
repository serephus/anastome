use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::pathfilter::PathFilter;

/// Path of the repository configuration on the base branch.
pub const CONFIG_PATH: &str = ".github/anastome.yml";

/// A `.github/anastome.yml` that exists but cannot be used.
///
/// This wraps the YAML/validation error so callers can tell a repository that
/// opted out (the file is missing) or a transient GitHub failure apart from a
/// configuration the user has to fix.
#[derive(Debug)]
pub struct InvalidConfig {
    detail: String,
}

impl InvalidConfig {
    pub fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
        }
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for InvalidConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for InvalidConfig {}

/// The invalid configuration in an error chain, if there is one.
pub fn invalid_config(err: &anyhow::Error) -> Option<&InvalidConfig> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<InvalidConfig>())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    pub version: u32,
    pub base: String,
    #[serde(default)]
    pub enqueue: EnqueueConfig,
    #[serde(default)]
    pub labels: LabelsConfig,
    #[serde(default)]
    pub committer: CommitterConfig,
    pub ci: CiConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub commands: CommandsConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnqueueConfig {
    /// PR authors that enter the queue without `@anastome enqueue`.
    #[serde(default)]
    pub auto_authors: Vec<String>,
    /// Labels that move a PR to `excluded`.
    #[serde(default)]
    pub exclude_labels: Vec<String>,
}

/// Labels anastome keeps in sync with each PR's persisted state. They are
/// advisory: a failed label API call never blocks a queue transition.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabelsConfig {
    #[serde(default = "default_labels_enabled")]
    pub enabled: bool,
    /// Prefix of the managed labels; suffixes are fixed (`-queue`, `-checks`,
    /// `-failed`, `-merged`).
    #[serde(default = "default_label_prefix")]
    pub prefix: String,
}

impl Default for LabelsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            prefix: default_label_prefix(),
        }
    }
}

/// Identity used as the committer of rebased commits. The original authors
/// are preserved.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitterConfig {
    #[serde(default = "default_committer_name")]
    pub name: String,
    #[serde(default = "default_committer_email")]
    pub email: String,
}

impl Default for CommitterConfig {
    fn default() -> Self {
        Self {
            name: default_committer_name(),
            email: default_committer_email(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CiConfig {
    /// Workflows the bot dispatches on the rebased head.
    pub workflows: Vec<WorkflowConfig>,
    /// Check contexts that are always required, regardless of path filters.
    #[serde(default)]
    pub required_checks: Vec<String>,
    #[serde(
        default = "default_ci_timeout",
        deserialize_with = "duration::deserialize"
    )]
    pub timeout: Duration,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowConfig {
    /// Workflow file name, e.g. `dev.yml`.
    pub file: String,
    /// First-match-wins filter over the PR's changed paths. Empty dispatches
    /// the workflow for every PR.
    #[serde(default)]
    pub paths: PathFilter,
    /// Check contexts this workflow must produce when it is dispatched.
    #[serde(default)]
    pub required_checks: Vec<String>,
}

/// PR metadata available as built-in `workflow_dispatch` inputs when the
/// workflow declares them.
#[derive(Debug, Clone, Default)]
pub struct DispatchContext {
    pub title: String,
    pub commit_message: String,
    pub number: u64,
    pub head_ref: String,
    pub head_sha: String,
    pub author: String,
}

impl DispatchContext {
    pub fn value(&self, name: &str) -> Option<String> {
        Some(match name {
            "title" => self.title.clone(),
            "commit_message" => self.commit_message.clone(),
            "commit_subject" => self
                .commit_message
                .lines()
                .next()
                .unwrap_or_default()
                .trim_end()
                .to_owned(),
            "number" => self.number.to_string(),
            "head_ref" => self.head_ref.clone(),
            "head_sha" => self.head_sha.clone(),
            "author" => self.author.clone(),
            _ => return None,
        })
    }

    /// Map declared workflow input names to their values. Inputs not in the
    /// built-in set are left to their workflow defaults.
    pub fn inputs_for<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
    ) -> BTreeMap<String, String> {
        names
            .into_iter()
            .filter_map(|name| self.value(name).map(|value| (name.to_owned(), value)))
            .collect()
    }
}

/// Which expensive values the declared inputs need; lets callers skip the PR
/// lookup and git call when no input references them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DispatchNeeds {
    pub title: bool,
    pub commit: bool,
}

impl DispatchNeeds {
    pub fn scan_input_name(&mut self, name: &str) {
        match name {
            "title" => self.title = true,
            "commit_message" | "commit_subject" => self.commit = true,
            _ => {}
        }
    }
}

impl CiConfig {
    /// Checks that must be green on the tested head: the always-required set
    /// plus the checks of every workflow whose path filter matches.
    pub fn required_checks_for(&self, changed: &[String]) -> Vec<String> {
        self.required_checks_matching(|workflow| workflow.paths.matches_any(changed))
    }

    /// Every configured check. A user-triggered `run` dispatches all workflows,
    /// ignoring path filters, so it waits for all of them.
    pub fn all_required_checks(&self) -> Vec<String> {
        self.required_checks_matching(|_| true)
    }

    fn required_checks_matching(&self, include: impl Fn(&WorkflowConfig) -> bool) -> Vec<String> {
        let mut checks = self.required_checks.clone();
        for workflow in self.workflows.iter().filter(|workflow| include(workflow)) {
            for check in &workflow.required_checks {
                if !checks.contains(check) {
                    checks.push(check.clone());
                }
            }
        }
        checks
    }

    /// Workflows whose path filter matches at least one changed path.
    pub fn workflows_for<'a>(&'a self, changed: &[String]) -> Vec<&'a WorkflowConfig> {
        self.workflows
            .iter()
            .filter(|workflow| workflow.paths.matches_any(changed))
            .collect()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    #[serde(default = "default_max_queue")]
    pub max_queue: usize,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_attempts: default_max_attempts(),
            max_queue: default_max_queue(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandsConfig {
    #[serde(default = "default_prefix")]
    pub prefix: String,
    #[serde(
        default = "default_run_cooldown",
        deserialize_with = "duration::deserialize"
    )]
    pub run_cooldown: Duration,
    #[serde(default = "default_roles")]
    pub enqueue_roles: Vec<Role>,
    /// The PR author is always allowed to `run` in addition to these roles.
    #[serde(default = "default_roles")]
    pub run_roles: Vec<Role>,
}

impl Default for CommandsConfig {
    fn default() -> Self {
        Self {
            prefix: default_prefix(),
            run_cooldown: default_run_cooldown(),
            enqueue_roles: default_roles(),
            run_roles: default_roles(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Admin,
    Maintain,
    Write,
    Triage,
    Read,
}

impl Role {
    /// GitHub returns a legacy base `permission` plus an optional `role_name`.
    pub fn from_github(permission: &str, role_name: Option<&str>) -> Option<Self> {
        match role_name
            .unwrap_or(permission)
            .to_ascii_lowercase()
            .as_str()
        {
            "admin" => Some(Self::Admin),
            "maintain" => Some(Self::Maintain),
            "write" | "push" => Some(Self::Write),
            "triage" => Some(Self::Triage),
            "read" | "pull" => Some(Self::Read),
            _ => None,
        }
    }

    pub fn rank(self) -> u8 {
        match self {
            Self::Admin => 4,
            Self::Maintain => 3,
            Self::Write => 2,
            Self::Triage => 1,
            Self::Read => 0,
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Admin => "admin",
            Self::Maintain => "maintain",
            Self::Write => "write",
            Self::Triage => "triage",
            Self::Read => "read",
        };
        f.write_str(s)
    }
}

impl RepoConfig {
    pub fn parse(text: &str) -> Result<Self> {
        Self::parse_inner(text)
            .map_err(|err| anyhow::Error::new(InvalidConfig::new(format!("{err:#}"))))
    }

    fn parse_inner(text: &str) -> Result<Self> {
        let cfg: Self =
            serde_norway::from_str(text).context("parse .github/anastome.yml as YAML")?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != 1 {
            bail!("unsupported config version {} (expected 1)", self.version);
        }
        if self.base.trim().is_empty()
            || self.base.contains(char::is_whitespace)
            || self.base.starts_with("refs/")
        {
            bail!("invalid base branch `{}`", self.base);
        }
        if self.ci.workflows.is_empty() {
            bail!("ci.workflows must list at least one workflow");
        }
        let mut seen = HashSet::new();
        let mut any_check = !self.ci.required_checks.is_empty();
        for check in &self.ci.required_checks {
            if check.trim().is_empty() {
                bail!("ci.required_checks contains an empty check name");
            }
        }
        for workflow in &self.ci.workflows {
            if workflow.file.trim().is_empty() {
                bail!("ci.workflows contains a workflow with an empty file name");
            }
            if workflow.file.contains('/') || workflow.file.contains('\\') {
                bail!(
                    "ci.workflows file `{}` must be a file name, not a path",
                    workflow.file
                );
            }
            if !seen.insert(&workflow.file) {
                bail!("ci.workflows lists `{}` more than once", workflow.file);
            }
            for check in &workflow.required_checks {
                if check.trim().is_empty() {
                    bail!(
                        "ci.workflows `{}` contains an empty check name",
                        workflow.file
                    );
                }
                any_check = true;
            }
        }
        if !any_check {
            bail!(
                "ci.required_checks or a workflow's required_checks must list at least one check"
            );
        }
        if self.ci.timeout.is_zero() {
            bail!("ci.timeout must be greater than zero");
        }
        if self.limits.max_attempts == 0 {
            bail!("limits.max_attempts must be at least 1");
        }
        if self.limits.max_queue == 0 {
            bail!("limits.max_queue must be at least 1");
        }
        if !self.commands.prefix.starts_with('@') || self.commands.prefix.len() < 2 {
            bail!("commands.prefix must start with `@`");
        }
        if self.committer.name.trim().is_empty() {
            bail!("committer.name must not be empty");
        }
        if !self.committer.email.contains('@') {
            bail!("committer.email must look like an email address");
        }
        for author in &self.enqueue.auto_authors {
            if author.trim().is_empty() {
                bail!("enqueue.auto_authors contains an empty login");
            }
        }
        let prefix = &self.labels.prefix;
        if prefix.trim().is_empty() {
            bail!("labels.prefix must not be empty");
        }
        if !prefix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            bail!("labels.prefix may only contain letters, digits, `-`, `_`, or `.`");
        }
        // GitHub rejects label names longer than 50 characters.
        const LONGEST_SUFFIX: usize = "-checks".len();
        if prefix.len() + LONGEST_SUFFIX > 50 {
            bail!(
                "labels.prefix is too long (at most {} characters)",
                50 - LONGEST_SUFFIX
            );
        }
        Ok(())
    }

    /// Configurations that are valid but almost certainly not what the user
    /// meant. Logged at load time; they never stop the repository.
    pub fn warnings(&self) -> Vec<String> {
        self.ci
            .workflows
            .iter()
            .filter_map(|workflow| {
                workflow
                    .paths
                    .warning()
                    .map(|warning| format!("ci.workflows `{}`: {warning}", workflow.file))
            })
            .collect()
    }

    pub fn is_auto_author(&self, login: &str) -> bool {
        self.enqueue
            .auto_authors
            .iter()
            .any(|author| author.eq_ignore_ascii_case(login))
    }

    pub fn excluded_by<'a>(&'a self, labels: &[String]) -> Option<&'a str> {
        self.enqueue
            .exclude_labels
            .iter()
            .find(|label| labels.iter().any(|l| l.eq_ignore_ascii_case(label)))
            .map(String::as_str)
    }

    pub fn role_allowed(&self, roles: &[Role], role: Role) -> bool {
        roles.iter().any(|allowed| allowed.rank() >= role.rank())
    }
}

mod duration {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Secs(u64),
        Text(String),
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Duration, D::Error>
    where
        D: Deserializer<'de>,
    {
        match Raw::deserialize(deserializer)? {
            Raw::Secs(secs) => Ok(Duration::from_secs(secs)),
            Raw::Text(text) => super::parse_duration(&text).map_err(serde::de::Error::custom),
        }
    }
}

pub fn parse_duration(input: &str) -> Result<Duration> {
    let input = input.trim();
    if input.is_empty() {
        bail!("empty duration");
    }
    let split = input
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(input.len());
    let (digits, unit) = input.split_at(split);
    let value: u64 = digits
        .parse()
        .context("duration must start with a number")?;
    let seconds = match unit.trim() {
        "" | "s" | "sec" | "secs" => value,
        "m" | "min" | "mins" => value * 60,
        "h" | "hr" | "hrs" => value * 3600,
        "d" | "day" | "days" => value * 86400,
        other => bail!("unknown duration unit `{other}` (use s, m, h, d)"),
    };
    Ok(Duration::from_secs(seconds))
}

fn default_ci_timeout() -> Duration {
    Duration::from_secs(3 * 3600)
}

fn default_max_attempts() -> u32 {
    3
}

fn default_max_queue() -> usize {
    20
}

fn default_prefix() -> String {
    "@anastome".into()
}

fn default_labels_enabled() -> bool {
    true
}

fn default_label_prefix() -> String {
    "anastome".into()
}

fn default_run_cooldown() -> Duration {
    Duration::from_secs(10 * 60)
}

fn default_committer_name() -> String {
    "anastome".into()
}

fn default_committer_email() -> String {
    "anastome@users.noreply.github.com".into()
}

fn default_roles() -> Vec<Role> {
    vec![Role::Admin, Role::Maintain, Role::Write]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_parses() {
        let cfg = RepoConfig::parse(include_str!("../examples/config.example.yml")).unwrap();
        assert_eq!(cfg.base, "main");
        assert_eq!(cfg.ci.workflows.len(), 1);
        assert_eq!(cfg.ci.workflows[0].file, "dev.yml");
        assert!(cfg.ci.workflows[0].paths.is_empty());
        assert_eq!(cfg.ci.timeout, Duration::from_secs(3600));
        assert!(cfg.is_auto_author("Dependabot[bot]"));
        assert!(cfg.is_auto_author("Serephus"));
        assert_eq!(cfg.limits.max_attempts, 3);
        assert_eq!(cfg.committer.name, "anastome");
    }

    #[test]
    fn deployed_config_parses() {
        RepoConfig::parse(include_str!("../.github/anastome.yml")).unwrap();
    }

    #[test]
    fn invalid_config_is_identifiable() {
        // The old schema: a list of strings instead of workflow objects.
        let text = r#"
version: 1
base: main
ci:
  workflows: [check.yml]
  required_checks: [check]
"#;
        let err = RepoConfig::parse(text).unwrap_err();
        let invalid = invalid_config(&err).expect("parse errors are configuration errors");
        assert!(invalid.detail().contains("check.yml"));
        assert!(invalid.detail().contains("WorkflowConfig"));
    }

    #[test]
    fn path_filters_select_checks() {
        let text = r#"
version: 1
base: main
ci:
  workflows:
    - file: code.yml
      paths: ['!docs/**']
      required_checks: [code]
    - file: docs.yml
      paths: ['docs/**', '!**']
      required_checks: [docs]
  required_checks: [always]
"#;
        let cfg = RepoConfig::parse(text).unwrap();

        assert_eq!(
            cfg.ci.required_checks_for(&["docs/a.md".to_owned()]),
            vec!["always", "docs"]
        );
        assert_eq!(
            cfg.ci.required_checks_for(&["src/a.rs".to_owned()]),
            vec!["always", "code"]
        );
        assert_eq!(cfg.ci.required_checks_for(&[]), vec!["always"]);
        assert_eq!(cfg.ci.all_required_checks(), vec!["always", "code", "docs"]);
    }

    #[test]
    fn builtin_inputs_map_declared_names_to_pr_context() {
        let ctx = DispatchContext {
            title: "Add inputs".into(),
            commit_message: "Add inputs\n\nLonger body".into(),
            number: 42,
            head_ref: "feature".into(),
            head_sha: "abc123".into(),
            author: "alice".into(),
        };
        assert_eq!(
            ctx.inputs_for([
                "title",
                "commit_message",
                "commit_subject",
                "number",
                "head_ref",
                "head_sha",
                "author",
                "unknown",
            ]),
            BTreeMap::from([
                ("author".to_owned(), "alice".to_owned()),
                (
                    "commit_message".to_owned(),
                    "Add inputs\n\nLonger body".to_owned()
                ),
                ("commit_subject".to_owned(), "Add inputs".to_owned()),
                ("head_ref".to_owned(), "feature".to_owned()),
                ("head_sha".to_owned(), "abc123".to_owned()),
                ("number".to_owned(), "42".to_owned()),
                ("title".to_owned(), "Add inputs".to_owned()),
            ])
        );
    }

    #[test]
    fn missing_paths_dispatches_everything() {
        let text = r#"
version: 1
base: main
ci:
  workflows:
    - file: dev.yml
      required_checks: [check]
"#;
        let cfg = RepoConfig::parse(text).unwrap();
        assert_eq!(cfg.ci.workflows_for(&[]).len(), 1);
        assert_eq!(cfg.ci.workflows_for(&["anything".to_owned()]).len(), 1);
    }

    #[test]
    fn blank_paths_is_an_empty_filter() {
        let text = r#"
version: 1
base: main
ci:
  workflows:
    - file: dev.yml
      paths:
      required_checks: [check]
"#;
        let cfg = RepoConfig::parse(text).unwrap();
        assert!(cfg.ci.workflows[0].paths.is_empty());
    }

    #[test]
    fn positive_only_paths_warns() {
        let text = r#"
version: 1
base: main
ci:
  workflows:
    - file: dev.yml
      paths: ['src/**']
      required_checks: [check]
"#;
        let cfg = RepoConfig::parse(text).unwrap();
        assert_eq!(cfg.warnings().len(), 1);
        assert!(cfg.warnings()[0].contains("dev.yml"));
    }

    #[test]
    fn checks_can_live_only_on_workflows() {
        let text = r#"
version: 1
base: main
ci:
  workflows:
    - file: dev.yml
      required_checks: [check]
"#;
        assert!(RepoConfig::parse(text).is_ok());
    }

    #[test]
    fn a_config_without_checks_is_rejected() {
        let text = r#"
version: 1
base: main
ci:
  workflows:
    - file: dev.yml
"#;
        assert!(RepoConfig::parse(text).is_err());
    }

    #[test]
    fn duplicate_workflows_are_rejected() {
        let text = r#"
version: 1
base: main
ci:
  workflows:
    - file: dev.yml
      required_checks: [check]
    - file: dev.yml
"#;
        assert!(RepoConfig::parse(text).is_err());
    }

    #[test]
    fn invalid_path_patterns_are_rejected() {
        let text = r#"
version: 1
base: main
ci:
  workflows:
    - file: dev.yml
      paths: ['/src/**']
      required_checks: [check]
"#;
        assert!(RepoConfig::parse(text).is_err());
    }

    #[test]
    fn committer_can_be_overridden() {
        let text = include_str!("../examples/config.example.yml").replace(
            "  name: anastome\n  email: anastome@users.noreply.github.com",
            "  name: ci-bot\n  email: ci-bot@example.com",
        );
        let cfg = RepoConfig::parse(&text).unwrap();
        assert_eq!(cfg.committer.name, "ci-bot");
        assert_eq!(cfg.committer.email, "ci-bot@example.com");
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("10m").unwrap(), Duration::from_secs(600));
        assert_eq!(parse_duration("3h").unwrap(), Duration::from_secs(10800));
        assert_eq!(parse_duration("90").unwrap(), Duration::from_secs(90));
        assert!(parse_duration("3w").is_err());
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let mut text = include_str!("../examples/config.example.yml").to_string();
        text.push_str("\nunknown: true\n");
        assert!(RepoConfig::parse(&text).is_err());
    }

    #[test]
    fn bad_version_is_rejected() {
        let text =
            include_str!("../examples/config.example.yml").replace("version: 1", "version: 2");
        assert!(RepoConfig::parse(&text).is_err());
    }

    #[test]
    fn exclusion_is_case_insensitive() {
        let cfg = RepoConfig::parse(include_str!("../examples/config.example.yml")).unwrap();
        let labels = vec!["WIP".to_string()];
        assert_eq!(cfg.excluded_by(&labels), Some("wip"));
    }

    #[test]
    fn labels_default_on() {
        let cfg = RepoConfig::parse(include_str!("../examples/config.example.yml")).unwrap();
        assert!(cfg.labels.enabled);
        assert_eq!(cfg.labels.prefix, "anastome");
    }

    #[test]
    fn labels_can_be_disabled_and_renamed() {
        let text = include_str!("../examples/config.example.yml")
            .replace("enabled: true", "enabled: false")
            .replace("prefix: anastome", "prefix: mq");
        let cfg = RepoConfig::parse(&text).unwrap();
        assert!(!cfg.labels.enabled);
        assert_eq!(cfg.labels.prefix, "mq");
    }

    #[test]
    fn bad_label_prefix_is_rejected() {
        let text = include_str!("../examples/config.example.yml")
            .replace("prefix: anastome", "prefix: \"bad prefix\"");
        assert!(RepoConfig::parse(&text).is_err());

        let text = include_str!("../examples/config.example.yml")
            .replace("prefix: anastome", "prefix: \"\"");
        assert!(RepoConfig::parse(&text).is_err());
    }
}
