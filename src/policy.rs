use crate::config::RepoConfig;

/// The subset of a GitHub pull request the queue policy needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSnapshot {
    pub number: u64,
    pub author: String,
    pub base: String,
    pub head_ref: String,
    pub head_sha: String,
    /// `full_name` of the head repository; `None` for a deleted fork.
    pub head_repo_full_name: Option<String>,
    /// Whether the fork author allowed maintainers to update the PR branch.
    pub maintainer_can_modify: bool,
    /// GitHub's `state`: `open` or `closed`.
    pub state: String,
    pub draft: bool,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Blocked {
    #[error("PR is {0}, not open")]
    NotOpen(String),
    #[error("PR is a draft")]
    Draft,
    #[error("PR targets `{found}`, not `{expected}`")]
    WrongBase { found: String, expected: String },
    #[error("PR head is a fork without maintainer edits enabled")]
    Fork,
    #[error("PR carries exclude label `{0}`")]
    Excluded(String),
}

/// I1 policy: who/what may enter the queue. Approval/CI are *not* part of this.
pub fn eligible(cfg: &RepoConfig, pr: &PrSnapshot, repo_full_name: &str) -> Result<(), Blocked> {
    if !pr.state.eq_ignore_ascii_case("open") {
        return Err(Blocked::NotOpen(pr.state.clone()));
    }
    if pr.base != cfg.base {
        return Err(Blocked::WrongBase {
            found: pr.base.clone(),
            expected: cfg.base.clone(),
        });
    }
    if pr.draft {
        return Err(Blocked::Draft);
    }
    if pr.head_repo_full_name.as_deref() != Some(repo_full_name) && !pr.maintainer_can_modify {
        return Err(Blocked::Fork);
    }
    if let Some(label) = cfg.excluded_by(&pr.labels) {
        return Err(Blocked::Excluded(label.to_owned()));
    }
    Ok(())
}

/// Whether this author's PRs enter the queue without an explicit command.
pub fn is_auto_author(cfg: &RepoConfig, login: &str) -> bool {
    cfg.is_auto_author(login)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> RepoConfig {
        RepoConfig::parse(include_str!("../examples/config.example.yml")).unwrap()
    }

    fn pr() -> PrSnapshot {
        PrSnapshot {
            number: 1,
            author: "serephus".into(),
            base: "main".into(),
            head_ref: "feature".into(),
            head_sha: "a".repeat(40),
            head_repo_full_name: Some("serephus/nyx".into()),
            maintainer_can_modify: false,
            state: "open".into(),
            draft: false,
            labels: Vec::new(),
        }
    }

    #[test]
    fn happy_path() {
        assert_eq!(eligible(&cfg(), &pr(), "serephus/nyx"), Ok(()));
    }

    #[test]
    fn drafts_are_blocked() {
        let mut pr = pr();
        pr.draft = true;
        assert_eq!(eligible(&cfg(), &pr, "serephus/nyx"), Err(Blocked::Draft));
    }

    #[test]
    fn forks_are_blocked_without_maintainer_edits() {
        let mut pr = pr();
        pr.head_repo_full_name = Some("someone/nyx".into());
        assert_eq!(eligible(&cfg(), &pr, "serephus/nyx"), Err(Blocked::Fork));
    }

    #[test]
    fn forks_with_maintainer_edits_are_allowed() {
        let mut pr = pr();
        pr.head_repo_full_name = Some("someone/nyx".into());
        pr.maintainer_can_modify = true;
        assert_eq!(eligible(&cfg(), &pr, "serephus/nyx"), Ok(()));
    }

    #[test]
    fn exclude_labels_are_blocked() {
        let mut pr = pr();
        pr.labels = vec!["WIP".into()];
        assert_eq!(
            eligible(&cfg(), &pr, "serephus/nyx"),
            Err(Blocked::Excluded("wip".into()))
        );
    }

    #[test]
    fn wrong_base_is_blocked() {
        let mut pr = pr();
        pr.base = "dev".into();
        assert!(matches!(
            eligible(&cfg(), &pr, "serephus/nyx"),
            Err(Blocked::WrongBase { .. })
        ));
    }
}
