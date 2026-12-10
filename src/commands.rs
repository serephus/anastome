#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Enqueue,
    Run {
        rebase: bool,
    },
    Status,
    /// Set (`Some`) or clear (`None`) the PR this one must wait for.
    Depend {
        on: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    /// The comment does not start with the configured prefix.
    NotAddressed,
    /// Bare prefix, `help`, or an empty command.
    Help,
    /// Addressed, but the command or arguments are unknown.
    Unknown,
    Command(Command),
}

/// Parse an issue comment body addressed to the bot.
///
/// `@anastome enqueue`
/// `@anastome run`
/// `@anastome run --rebase`
/// `@anastome status`
/// `@anastome depend #123`
/// `@anastome depend none`
pub fn parse(prefix: &str, body: &str) -> Parsed {
    let body = body.trim_start();
    let Some(rest) = strip_prefix_ci(body, prefix) else {
        return Parsed::NotAddressed;
    };
    // The prefix must be a whole word: `@anastomex` is not addressed to us.
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return Parsed::NotAddressed;
    }

    let mut words = rest.split_whitespace();
    let Some(command) = words.next() else {
        return Parsed::Help;
    };

    match command.to_ascii_lowercase().as_str() {
        "help" => Parsed::Help,
        "enqueue" => {
            if words.next().is_some() {
                Parsed::Unknown
            } else {
                Parsed::Command(Command::Enqueue)
            }
        }
        "run" => match words.next().map(str::to_ascii_lowercase).as_deref() {
            None => Parsed::Command(Command::Run { rebase: false }),
            Some("--rebase") if words.next().is_none() => {
                Parsed::Command(Command::Run { rebase: true })
            }
            Some(_) => Parsed::Unknown,
        },
        "status" => {
            if words.next().is_some() {
                Parsed::Unknown
            } else {
                Parsed::Command(Command::Status)
            }
        }
        "depend" => match words.next() {
            Some(arg) if words.next().is_none() => {
                if arg.eq_ignore_ascii_case("none") {
                    Parsed::Command(Command::Depend { on: None })
                } else {
                    match parse_pr_number(arg) {
                        Some(on) => Parsed::Command(Command::Depend { on: Some(on) }),
                        None => Parsed::Unknown,
                    }
                }
            }
            _ => Parsed::Unknown,
        },
        _ => Parsed::Unknown,
    }
}

/// Accept `#123` and `123`, but nothing else.
fn parse_pr_number(arg: &str) -> Option<u64> {
    let digits = arg.strip_prefix('#').unwrap_or(arg);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok().filter(|number| *number > 0)
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&text[prefix.len()..])
    } else {
        None
    }
}

pub const HELP: &str =
    "commands: `enqueue`, `run`, `run --rebase`, `status`, `depend #123`, `depend none`";

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "@anastome";

    #[test]
    fn parses_commands() {
        assert_eq!(
            parse(P, "@anastome enqueue"),
            Parsed::Command(Command::Enqueue)
        );
        assert_eq!(
            parse(P, "  @ANASTOME   run  "),
            Parsed::Command(Command::Run { rebase: false })
        );
        assert_eq!(
            parse(P, "@anastome run --rebase"),
            Parsed::Command(Command::Run { rebase: true })
        );
        assert_eq!(
            parse(P, " @ANASTOME  Status "),
            Parsed::Command(Command::Status)
        );
        assert_eq!(
            parse(P, "@anastome depend #123"),
            Parsed::Command(Command::Depend { on: Some(123) })
        );
        assert_eq!(
            parse(P, "  @ANASTOME   DEPEND   42 "),
            Parsed::Command(Command::Depend { on: Some(42) })
        );
        assert_eq!(
            parse(P, "@anastome depend none"),
            Parsed::Command(Command::Depend { on: None })
        );
    }

    #[test]
    fn ignores_other_comments() {
        assert_eq!(parse(P, "hello"), Parsed::NotAddressed);
        assert_eq!(parse(P, "@anastomex enqueue"), Parsed::NotAddressed);
        assert_eq!(parse(P, "@other enqueue"), Parsed::NotAddressed);
    }

    #[test]
    fn rejects_bad_arguments() {
        assert_eq!(parse(P, "@anastome enqueue --rebase"), Parsed::Unknown);
        assert_eq!(parse(P, "@anastome run --force"), Parsed::Unknown);
        assert_eq!(parse(P, "@anastome run --rebase now"), Parsed::Unknown);
        assert_eq!(parse(P, "@anastome status now"), Parsed::Unknown);
        assert_eq!(parse(P, "@anastome dequeue"), Parsed::Unknown);
        assert_eq!(parse(P, "@anastome depend"), Parsed::Unknown);
        assert_eq!(parse(P, "@anastome depend #0"), Parsed::Unknown);
        assert_eq!(parse(P, "@anastome depend #abc"), Parsed::Unknown);
        assert_eq!(parse(P, "@anastome depend #12x"), Parsed::Unknown);
        assert_eq!(parse(P, "@anastome depend #1 #2"), Parsed::Unknown);
        assert_eq!(parse(P, "@anastome depend 1 now"), Parsed::Unknown);
    }

    #[test]
    fn help() {
        assert_eq!(parse(P, "@anastome"), Parsed::Help);
        assert_eq!(parse(P, "@anastome help"), Parsed::Help);
    }
}
