#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Enqueue,
    Run { rebase: bool },
    Status,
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
        _ => Parsed::Unknown,
    }
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&text[prefix.len()..])
    } else {
        None
    }
}

pub const HELP: &str = "commands: `enqueue`, `run`, `run --rebase`, `status`";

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
    }

    #[test]
    fn help() {
        assert_eq!(parse(P, "@anastome"), Parsed::Help);
        assert_eq!(parse(P, "@anastome help"), Parsed::Help);
    }
}
