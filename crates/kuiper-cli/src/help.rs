//! `kuiper help`, drawn like nx 0.x's: commands in groups, names in cyan, one
//! line each. The commands, their arguments and their descriptions come from
//! clap's definitions, so there is one place to change them.

use clap::CommandFactory;

use crate::Cli;
use crate::ui::{Problem, Stream, pad};

const TAGLINE: &str = "· Install nixpkgs packages from the binary cache";
const GROUPS: [&str; 2] = ["Packages", "Maintenance"];

const PLACEMENT: &[(&str, &str)] = &[
    ("add", "Packages"),
    ("remove", "Packages"),
    ("upgrade", "Packages"),
    ("sync", "Packages"),
    ("preinstall", "Packages"),
    ("run", "Packages"),
    ("shell", "Packages"),
    ("list", "Packages"),
    ("search", "Packages"),
    ("info", "Packages"),
    ("tap", "Packages"),
    ("generations", "Maintenance"),
    ("diff", "Maintenance"),
    ("pin", "Maintenance"),
    ("unpin", "Maintenance"),
    ("rollback", "Maintenance"),
    ("gc", "Maintenance"),
];

pub fn group(name: &str) -> &'static str {
    PLACEMENT
        .iter()
        .find(|(command, _)| *command == name)
        .map_or("", |(_, group)| group)
}

pub fn main(s: &mut Stream) {
    let cli = Cli::command();
    let st = s.style;
    s.raw(format_args!(
        "\n  {} {}\n\n",
        st.bold("kuiper"),
        st.dim(TAGLINE)
    ));
    s.raw(format_args!(
        "  {} kuiper <command> [args]\n",
        st.bold("Usage:")
    ));
    // One column for every description: the longest usage, plus two.
    let width = cli
        .get_subcommands()
        .filter(|c| !c.is_hide_set())
        .map(|c| c.get_name().len() + usage_args(c).len() + 2)
        .max()
        .unwrap_or(0)
        .max(22);
    for heading in GROUPS {
        let commands: Vec<_> = cli
            .get_subcommands()
            .filter(|c| !c.is_hide_set() && group(c.get_name()) == heading)
            .collect();
        if commands.is_empty() {
            continue;
        }
        s.raw(format_args!("\n  {}\n", st.dim(heading)));
        for c in commands {
            let name = c.get_name();
            let args = usage_args(c);
            let left = format!("{}{}", st.cyan(name), args);
            let about = c.get_about().map(ToString::to_string).unwrap_or_default();
            s.raw(format_args!("    {}{about}\n", pad(&left, width)));
        }
    }
    s.raw(format_args!(
        "\n  {}\n\n",
        st.dim("Use kuiper <command> --help for options and --store DIR to select the store.")
    ));
}

/// Help for one command: usage, what it does, its arguments.
pub fn command(s: &mut Stream, name: &str) {
    let cli = Cli::command();
    let Some(c) = cli.find_subcommand(name) else {
        main(s);
        return;
    };
    let st = s.style;
    let about = c.get_about().map(ToString::to_string).unwrap_or_default();
    s.raw(format_args!(
        "\n  {} {}\n\n",
        st.bold(&format!("kuiper {name}")),
        st.dim(&format!("· {about}"))
    ));
    s.raw(format_args!(
        "  {} kuiper {}{}\n",
        st.bold("Usage:"),
        name,
        if c.has_subcommands() {
            " <command> [args]".to_owned()
        } else {
            usage_args(c)
        }
    ));
    let args: Vec<_> = c
        .get_arguments()
        .filter(|a| !a.is_hide_set() && !matches!(a.get_id().as_str(), "help" | "version"))
        .collect();
    if !args.is_empty() {
        s.raw(format_args!("\n  {}\n", st.dim("Options")));
        for a in args {
            let left = match (a.get_short(), a.get_long()) {
                (Some(short), Some(long)) => format!("-{short}, --{long}"),
                (None, Some(long)) => format!("--{long}"),
                (Some(short), None) => format!("-{short}"),
                (None, None) => format!("<{}>", a.get_id()),
            };
            let help = a.get_help().map(ToString::to_string).unwrap_or_default();
            s.raw(format_args!("    {}{help}\n", pad(&st.cyan(&left), 22)));
        }
    }
    s.blank();
}

/// ` <name>...` for positionals, ` [options]` when there are flags.
fn usage_args(c: &clap::Command) -> String {
    let mut out = String::new();
    let mut has_flags = false;
    for a in c.get_arguments() {
        if a.is_hide_set() || matches!(a.get_id().as_str(), "help" | "version") {
            continue;
        }
        if a.is_positional() {
            let name = a
                .get_value_names()
                .and_then(|v| v.first())
                .map_or_else(|| a.get_id().to_string(), ToString::to_string);
            let many = a.get_num_args().is_some_and(|n| n.max_values() > 1);
            let dots = if many { "..." } else { "" };
            let prefix = if a.is_last_set() { " -- " } else { " " };
            if a.is_required_set() {
                out.push_str(&format!("{prefix}<{name}>{dots}"));
            } else if a.is_last_set() {
                out.push_str(&format!(" [-- <{name}>{dots}]"));
            } else {
                out.push_str(&format!(" [{name}]{dots}"));
            }
        } else {
            has_flags = true;
        }
    }
    if has_flags {
        out.push_str(" [options]");
    }
    out
}

/// The command `--help` was asked about, if any: the first argument that
/// names a command (`kuiper list --help`, `kuiper help list`).
pub fn subcommand_from_args(args: impl Iterator<Item = String>) -> Option<String> {
    let cli = Cli::command();
    args.into_iter().find(|a| cli.find_subcommand(a).is_some())
}

/// clap's rendered error as kuiper's problem: drops the `error: ` prefix, the
/// usage block and clap's own "for more information" line, and turns
/// "a similar subcommand exists: 'add'" into "did you mean kuiper add?".
pub fn reword(rendered: &str) -> Problem {
    let mut lines = rendered.lines().map(str::trim).filter(|l| !l.is_empty());
    let message = lines
        .next()
        .map(|l| l.strip_prefix("error: ").unwrap_or(l))
        .unwrap_or("invalid arguments")
        .replace('\'', "")
        .replace("unrecognized subcommand", "unknown command:");
    let mut problem = Problem::new(message);
    let mut suggested = false;
    for tip in lines
        .filter_map(|l| l.strip_prefix("tip: "))
        .filter(|l| !l.starts_with("to pass"))
        .map(|l| l.replace('\'', ""))
    {
        if let Some(name) = tip.strip_prefix("a similar subcommand exists: ") {
            problem = problem.reason(format!("did you mean kuiper {name}?"));
            suggested = true;
        } else if let Some(arg) = tip.strip_prefix("a similar argument exists: ") {
            problem = problem.reason(format!("did you mean {arg}?"));
            suggested = true;
        } else {
            problem = problem.reason(tip);
        }
    }
    if !suggested {
        problem = problem.fix("Every command", "kuiper help");
    }
    problem
}

/// clap's "the following required arguments were not provided" as kuiper
/// says it: `kuiper add needs a package: kuiper add <package>...`. `None` for any
/// other error.
pub fn missing(err: &clap::Error) -> Option<String> {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    if err.kind() != ErrorKind::MissingRequiredArgument {
        return None;
    }
    let Some(ContextValue::Strings(args)) = err.get(ContextKind::InvalidArg) else {
        return None;
    };
    let usage = match err.get(ContextKind::Usage) {
        Some(ContextValue::StyledStr(u)) => u.to_string(),
        _ => return None,
    };
    Some(missing_message(&usage, args))
}

/// [`missing`] from clap's usage line and the missing arguments as clap
/// names them (`<PACKAGE>...`).
fn missing_message(usage: &str, args: &[String]) -> String {
    let path: Vec<&str> = usage
        .trim()
        .trim_start_matches("Usage:")
        .split_whitespace()
        .take_while(|w| !w.starts_with(['[', '<', '-']))
        .collect();
    let path = path.join(" ");
    let names: Vec<String> = args
        .iter()
        .map(|a| {
            let name = a
                .trim_end_matches("...")
                .trim_matches(['<', '>'])
                .to_lowercase()
                .replace(['_', '-'], " ")
                .replace('|', " or ");
            let article = if name.starts_with(['a', 'e', 'i', 'o', 'u']) {
                "an"
            } else {
                "a"
            };
            format!("{article} {name}")
        })
        .collect();
    let example: Vec<String> = args.iter().map(|a| a.to_lowercase()).collect();
    format!(
        "{path} needs {}: {path} {}",
        names.join(" and "),
        example.join(" ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{SharedBuf, Ui};

    #[test]
    fn every_command_is_in_a_listed_group() {
        for c in Cli::command()
            .get_subcommands()
            .filter(|c| !c.is_hide_set())
        {
            assert!(GROUPS.contains(&group(c.get_name())), "{}", c.get_name());
        }
    }

    #[test]
    fn main_help_lists_commands_in_groups() {
        let out = SharedBuf::default();
        let mut ui = Ui::plain(out.clone(), SharedBuf::default());
        main(&mut ui.out);
        let text = out.text();
        assert!(text.contains("  Usage: kuiper <command> [args]\n"));
        assert!(text.contains("\n  Maintenance\n"));
        assert!(text.contains("List profile generations"));
    }

    fn missing_for(args: &[&str]) -> Option<String> {
        Cli::command()
            .try_get_matches_from(args)
            .err()
            .and_then(|e| missing(&e))
    }

    #[test]
    fn says_what_a_command_needs() {
        assert_eq!(
            missing_for(&["kuiper", "add"]).as_deref(),
            Some("kuiper add needs a package: kuiper add <package>...")
        );
        assert_eq!(missing_for(&["kuiper", "frobnicate"]), None);
    }

    #[test]
    fn rewords_unknown_command_with_suggestion() {
        let err = Cli::command()
            .try_get_matches_from(["kuiper", "rolback"])
            .err()
            .map(|e| e.render().to_string())
            .unwrap_or_default();
        assert_eq!(
            reword(&err),
            Problem::new("unknown command: rolback").reason("did you mean kuiper rollback?")
        );
        let err = Cli::command()
            .try_get_matches_from(["kuiper", "frobnicate"])
            .err()
            .map(|e| e.render().to_string())
            .unwrap_or_default();
        assert_eq!(
            reword(&err),
            Problem::new("unknown command: frobnicate").fix("Every command", "kuiper help")
        );
    }

    #[test]
    fn finds_the_command_help_was_asked_about() {
        let args = ["help", "list"].map(String::from);
        assert_eq!(subcommand_from_args(args.into_iter()), Some("list".into()));
        assert_eq!(subcommand_from_args(std::iter::empty()), None);
    }
}
