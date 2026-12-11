use std::fmt;

use anyhow::{Result, bail};
use globset::{GlobBuilder, GlobMatcher};
use serde::de;
use serde::{Deserialize, Deserializer};

/// First-match-wins filter over the files a pull request changes.
///
/// A pattern prefixed with `!` excludes; every other pattern includes. The
/// first rule that matches a path decides, and a path that matches no rule is
/// included. An empty filter therefore dispatches every change, and a filter
/// with no `!` rule can never exclude anything.
#[derive(Clone, Default)]
pub struct PathFilter {
    rules: Vec<Rule>,
}

#[derive(Clone)]
struct Rule {
    matcher: GlobMatcher,
    include: bool,
    pattern: String,
}

impl PathFilter {
    pub fn new(patterns: &[String]) -> Result<Self> {
        let rules = patterns
            .iter()
            .map(|pattern| Rule::parse(pattern))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { rules })
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Whether one changed path is included.
    pub fn matches(&self, path: &str) -> bool {
        if self.rules.is_empty() {
            return true;
        }
        for rule in &self.rules {
            if rule.matcher.is_match(path) {
                return rule.include;
            }
        }
        true
    }

    /// Whether any changed path is included. An empty filter always matches;
    /// a non-empty filter with no changed paths does not.
    pub fn matches_any(&self, paths: &[String]) -> bool {
        if self.rules.is_empty() {
            return true;
        }
        paths.iter().any(|path| self.matches(path))
    }

    /// Warn about a filter that can never exclude a path. It is not an error:
    /// the filter is valid, it just includes every changed file.
    pub fn warning(&self) -> Option<String> {
        if !self.rules.is_empty() && self.rules.iter().all(|rule| rule.include) {
            Some(
                "paths has no `!` rule and can never exclude a file; every changed file is included"
                    .to_owned(),
            )
        } else {
            None
        }
    }
}

impl Rule {
    fn parse(pattern: &str) -> Result<Self> {
        let (include, glob) = match pattern.strip_prefix('!') {
            Some(rest) => (false, rest),
            None => (true, pattern),
        };
        if glob.trim().is_empty() {
            bail!("empty path pattern");
        }
        if glob.starts_with('/') || glob.starts_with("./") || glob.ends_with('/') {
            bail!("path pattern `{pattern}` must be repo-relative and must not end with `/`");
        }
        let matcher = GlobBuilder::new(glob)
            .literal_separator(true)
            .backslash_escape(false)
            .build()
            .map_err(|err| anyhow::anyhow!("invalid path pattern `{pattern}`: {err}"))?
            .compile_matcher();
        Ok(Self {
            matcher,
            include,
            pattern: pattern.to_owned(),
        })
    }
}

impl<'de> Deserialize<'de> for PathFilter {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // `paths:` (null) and `paths: []` behave identically: no filter.
        let patterns = Option::<Vec<String>>::deserialize(deserializer)?;
        Self::new(patterns.as_deref().unwrap_or_default()).map_err(de::Error::custom)
    }
}

impl fmt::Debug for PathFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.rules.iter().map(|rule| &rule.pattern))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter(patterns: &[&str]) -> PathFilter {
        let patterns = patterns
            .iter()
            .map(|pattern| (*pattern).to_owned())
            .collect::<Vec<_>>();
        PathFilter::new(&patterns).unwrap()
    }

    #[test]
    fn empty_matches_everything() {
        let f = PathFilter::default();
        assert!(f.matches("src/main.rs"));
        assert!(f.matches_any(&[]));
        assert!(f.warning().is_none());
    }

    #[test]
    fn first_match_wins() {
        let f = filter(&["!docs/**"]);
        assert!(!f.matches("docs/guide.md"));
        assert!(f.matches("src/main.rs"));

        let f = filter(&["src/**", "!**"]);
        assert!(f.matches("src/main.rs"));
        assert!(!f.matches("docs/guide.md"));

        // A positive rule after a broader negative cannot re-include.
        let f = filter(&["!docs/**", "docs/api/**"]);
        assert!(!f.matches("docs/api/x.md"));
    }

    #[test]
    fn exceptions_come_before_the_general_rule() {
        let f = filter(&["docs/api/**", "!docs/**"]);
        assert!(f.matches("docs/api/x.md"));
        assert!(!f.matches("docs/guide.md"));
        assert!(f.matches("src/main.rs"));
    }

    #[test]
    fn star_does_not_cross_directories() {
        let f = filter(&["src/*", "!**"]);
        assert!(f.matches("src/main.rs"));
        assert!(!f.matches("src/nested/main.rs"));
    }

    #[test]
    fn positive_only_is_a_warning() {
        let f = filter(&["src/**"]);
        assert!(f.warning().is_some());
        assert!(f.matches("docs/guide.md"));
    }

    #[test]
    fn a_negative_rule_removes_the_warning() {
        assert!(filter(&["src/**", "!**"]).warning().is_none());
        assert!(filter(&["!docs/**"]).warning().is_none());
    }

    #[test]
    fn rejects_invalid_patterns() {
        for pattern in ["", "   ", "/src/**", "./src/**", "src/"] {
            assert!(
                PathFilter::new(&[pattern.to_owned()]).is_err(),
                "accepted `{pattern}`"
            );
        }
    }

    #[test]
    fn zero_changed_paths_only_matches_an_empty_filter() {
        assert!(PathFilter::default().matches_any(&[]));
        assert!(!filter(&["!docs/**"]).matches_any(&[]));
        assert!(!filter(&["src/**"]).matches_any(&[]));
    }
}
