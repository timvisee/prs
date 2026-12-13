use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};

use anyhow::Result;
use clap::{ArgMatches, Command};
use clap_complete::shells;
use thiserror::Error;

use crate::cmd::matcher::{
    Matcher,
    internal::completions::{CompletionsMatcher, Shell},
    main::MainMatcher,
};

/// A file completions action.
pub struct Completions<'a> {
    cmd_matches: &'a ArgMatches,
}

impl<'a> Completions<'a> {
    /// Construct a new completions action.
    pub fn new(cmd_matches: &'a ArgMatches) -> Self {
        Self { cmd_matches }
    }

    /// Invoke the completions action.
    pub fn invoke(&self) -> Result<()> {
        // Create the command matchers
        let matcher_main = MainMatcher::with(self.cmd_matches).unwrap();
        let matcher_completions = CompletionsMatcher::with(self.cmd_matches).unwrap();

        // Obtian shells to generate completions for, build application definition
        let shells = matcher_completions.shells();
        let dir = matcher_completions.output();
        let quiet = matcher_main.quiet();
        let mut app = crate::cmd::handler::Handler::build();

        // If the directory does not exist yet, attempt to create it
        if !dir.is_dir() {
            fs::create_dir_all(&dir).map_err(Error::CreateOutputDir)?;
        }

        // Generate completions
        for shell in shells {
            if !quiet {
                eprint!(
                    "Generating completions for {}...",
                    format!("{shell}").to_lowercase()
                );
            }
            if matcher_completions.stdout() {
                generate(
                    shell,
                    &mut app,
                    matcher_completions.name(),
                    &mut std::io::stdout(),
                );
            } else {
                // Determine path of final file, create file, write completion script to it
                let path = dir.join(shell.file_name(&matcher_completions.name()));
                let mut file = File::create(path).map_err(Error::Write)?;
                generate(shell, &mut app, matcher_completions.name(), &mut file);
                file.sync_all().map_err(Error::Write)?;
            }
            if !quiet {
                eprintln!(" done.");
            }
        }

        Ok(())
    }
}

/// Generate completion script.
fn generate<S>(shell: Shell, app: &mut Command, bin_name: S, buf: &mut dyn Write)
where
    S: Into<String>,
{
    let bin_name = bin_name.into();

    match shell {
        Shell::Bash => {
            let mut inner_buf = Vec::new();
            clap_complete::generate(shells::Bash, app, bin_name, &mut inner_buf);

            // Patch bash completion to complete secret names
            let inner_buf = String::from_utf8(inner_buf)
                .expect("clap_complete::generate should always return valid utf-8")
                .replace("<QUERY>", SECRET_QUERY_CANDIDATES_COMMAND)
                .replace("[QUERY]", SECRET_QUERY_CANDIDATES_COMMAND);

            buf.write_fmt(format_args!("{inner_buf}"))
                .expect("failed to write to generated file"); // Same panic that clap_complete would trigger
        }
        Shell::Zsh => {
            let subcommand_aliases = zsh_subcommand_aliases(app);
            let mut inner_buf = Vec::new();
            clap_complete::generate(shells::Zsh, app, bin_name, &mut inner_buf);

            // Patch zsh completion to complete secret names
            let inner_buf = String::from_utf8(inner_buf)
                .expect("clap_complete::generate should always return valid utf-8");
            let inner_buf = patch_zsh_completions(&inner_buf, &subcommand_aliases);

            buf.write_fmt(format_args!("{inner_buf}"))
                .expect("failed to write to generated file"); // Same panic that clap_complete would trigger
        }
        // TODO: patch other completion scripts to complete secret names
        Shell::Elvish => clap_complete::generate(shells::Elvish, app, bin_name, buf),
        Shell::Fish => clap_complete::generate(shells::Fish, app, bin_name, buf),
        Shell::Nushell => {
            clap_complete::generate(clap_complete_nushell::Nushell, app, bin_name, buf)
        }
        Shell::PowerShell => clap_complete::generate(shells::PowerShell, app, bin_name, buf),
    }
}

const SECRET_QUERY_CANDIDATES_COMMAND: &str = "$(prs list --list --quiet)";
const ZSH_SECRET_QUERY_CANDIDATES: &str = ":QUERY -- Secret query:($(prs list --list --quiet))";

#[derive(Debug, Eq, PartialEq)]
struct ZshSubcommandAliases {
    parent: String,
    command: String,
    aliases: Vec<String>,
}

fn zsh_subcommand_aliases(command: &Command) -> Vec<ZshSubcommandAliases> {
    let mut aliases = Vec::new();
    collect_zsh_subcommand_aliases(command, &mut aliases);
    aliases
}

fn collect_zsh_subcommand_aliases(command: &Command, aliases: &mut Vec<ZshSubcommandAliases>) {
    let parent = command.get_name().to_owned();

    for subcommand in command.get_subcommands() {
        let subcommand_aliases = subcommand
            .get_all_aliases()
            .map(str::to_owned)
            .collect::<Vec<_>>();

        if !subcommand_aliases.is_empty() {
            aliases.push(ZshSubcommandAliases {
                parent: parent.clone(),
                command: subcommand.get_name().to_owned(),
                aliases: subcommand_aliases,
            });
        }

        collect_zsh_subcommand_aliases(subcommand, aliases);
    }
}

fn patch_zsh_completions(completions: &str, aliases: &[ZshSubcommandAliases]) -> String {
    let completions = patch_zsh_secret_query_completion(completions);
    patch_zsh_subcommand_alias_dispatch(&completions, aliases)
}

fn patch_zsh_secret_query_completion(completions: &str) -> String {
    let patched = completions.replace(
        ":QUERY -- Secret query:_default",
        ZSH_SECRET_QUERY_CANDIDATES,
    );

    if patched == completions {
        completions.replace(":QUERY -- Secret query:", ZSH_SECRET_QUERY_CANDIDATES)
    } else {
        patched
    }
}

fn patch_zsh_subcommand_alias_dispatch(
    completions: &str,
    aliases: &[ZshSubcommandAliases],
) -> String {
    let aliases_by_parent_command = aliases
        .iter()
        .map(|alias_group| {
            (
                (alias_group.parent.as_str(), alias_group.command.as_str()),
                alias_group.aliases.as_slice(),
            )
        })
        .collect::<HashMap<_, _>>();
    let mut patched = String::with_capacity(completions.len());
    let mut case_stack = Vec::new();
    let mut pending_state_case = false;

    for segment in completions.split_inclusive('\n') {
        let (line, line_ending) = split_line_ending(segment);
        let trimmed = line.trim();

        if pending_state_case {
            if let Some((_, parent, _)) = parse_zsh_case_pattern_line(line) {
                case_stack.push(ZshCaseContext::State(parent.to_owned()));
                pending_state_case = false;
                patched.push_str(line);
                patched.push_str(line_ending);
                continue;
            }

            pending_state_case = false;
        }

        if trimmed == "case $state in" {
            pending_state_case = true;
            patched.push_str(line);
            patched.push_str(line_ending);
            continue;
        }

        if trimmed.starts_with("case $line[") && trimmed.ends_with(" in") {
            let parent = case_stack
                .iter()
                .rev()
                .find_map(|case_context| match case_context {
                    ZshCaseContext::State(parent) => Some(parent.clone()),
                    ZshCaseContext::Line { .. } => None,
                })
                .unwrap_or_default();
            case_stack.push(ZshCaseContext::Line { parent });
            patched.push_str(line);
            patched.push_str(line_ending);
            continue;
        }

        if trimmed == "esac" {
            case_stack.pop();
            patched.push_str(line);
            patched.push_str(line_ending);
            continue;
        }

        if let Some(ZshCaseContext::Line { parent }) = case_stack.last()
            && let Some((prefix, command, suffix)) = parse_zsh_case_pattern_line(line)
            && let Some(command_aliases) =
                aliases_by_parent_command.get(&(parent.as_str(), command))
        {
            patched.push_str(prefix);
            patched.push('(');
            patched.push_str(command);

            for alias in command_aliases.iter() {
                patched.push('|');
                patched.push_str(alias);
            }

            patched.push(')');
            patched.push_str(suffix);
            patched.push_str(line_ending);
            continue;
        }

        patched.push_str(line);
        patched.push_str(line_ending);
    }

    patched
}

#[derive(Debug, Eq, PartialEq)]
enum ZshCaseContext {
    State(String),
    Line { parent: String },
}

fn split_line_ending(line: &str) -> (&str, &str) {
    if let Some(line) = line.strip_suffix("\r\n") {
        (line, "\r\n")
    } else if let Some(line) = line.strip_suffix('\n') {
        (line, "\n")
    } else {
        (line, "")
    }
}

fn parse_zsh_case_pattern_line(line: &str) -> Option<(&str, &str, &str)> {
    let start = line.find('(')?;
    let end = line[start + 1..].find(')')? + start + 1;
    let prefix = &line[..start];
    let name = &line[start + 1..end];
    let suffix = &line[end + 1..];

    if !prefix.trim().is_empty()
        || name.is_empty()
        || name.contains('|')
        || !suffix.trim().is_empty()
        || !name
            .chars()
            .all(|char| char.is_ascii_alphanumeric() || matches!(char, '-' | '_'))
    {
        return None;
    }

    Some((prefix, name, suffix))
}

#[derive(Debug, Error)]
pub enum Error {
    /// An error occurred while creating the output directory.
    #[error("failed to create output directory, it doesn't exist")]
    CreateOutputDir(#[source] io::Error),

    /// An error occurred while writing completion scripts to a file.
    #[error("failed to write completion script to file")]
    Write(#[source] io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_current_zsh_query_completion_action() {
        let completions = "'::QUERY -- Secret query:_default'\n':QUERY -- Secret query:_default'";

        let patched = patch_zsh_secret_query_completion(completions);

        assert!(patched.contains("'::QUERY -- Secret query:($(prs list --list --quiet))'"));
        assert!(patched.contains("':QUERY -- Secret query:($(prs list --list --quiet))'"));
        assert!(!patched.contains("Secret query:_default"));
    }

    #[test]
    fn patches_legacy_zsh_query_completion_action() {
        let completions = "'::QUERY -- Secret query:'\n':QUERY -- Secret query:'";

        let patched = patch_zsh_secret_query_completion(completions);

        assert!(patched.contains("'::QUERY -- Secret query:($(prs list --list --quiet))'"));
        assert!(patched.contains("':QUERY -- Secret query:($(prs list --list --quiet))'"));
    }

    #[test]
    fn generated_zsh_completions_use_secret_query_candidates_without_default_fallback() {
        let mut app = crate::cmd::handler::Handler::build();
        let mut buf = Vec::new();

        generate(Shell::Zsh, &mut app, "prs", &mut buf);

        let completions = String::from_utf8(buf).expect("zsh completions should be utf-8");
        assert!(completions.contains(":QUERY -- Secret query:($(prs list --list --quiet))"));
        assert!(!completions.contains(":QUERY -- Secret query:_default"));
        assert!(
            !completions.contains(":QUERY -- Secret query:($(prs list --list --quiet))_default")
        );
    }

    #[test]
    fn collects_hidden_subcommand_aliases_for_zsh_completion_patch() {
        let app = crate::cmd::handler::Handler::build();
        let aliases = zsh_subcommand_aliases(&app);

        let list = aliases
            .iter()
            .find(|alias_group| alias_group.parent == "prs" && alias_group.command == "list")
            .expect("list command aliases exist");

        assert_eq!(
            list.aliases,
            vec!["ls".to_string(), "l".to_string(), "search".to_string()]
        );
    }

    #[test]
    fn generated_zsh_completions_dispatch_hidden_subcommand_aliases() {
        let mut app = crate::cmd::handler::Handler::build();
        let mut buf = Vec::new();

        generate(Shell::Zsh, &mut app, "prs", &mut buf);

        let completions = String::from_utf8(buf).expect("zsh completions should be utf-8");
        assert!(completions.contains("'list:List all secrets'"));
        assert!(!completions.contains("'ls:List all secrets'"));
        assert!(completions.contains("(list|ls|l|search)\n_arguments"));
        assert!(completions.contains("'generate:Generate a secure secret'"));
        assert!(!completions.contains("'gen:Generate a secure secret'"));
        assert!(completions.contains("(generate|gen|g|random|pwgen)\n_arguments"));
    }
}
