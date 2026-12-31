//! Keeps the manual's command reference in step with the argument grammar.
//!
//! `docs/manual/src/reference/cli.md` is written by hand, except for blocks
//! between `<!-- generated: NAME -->` and `<!-- end generated -->`: the table
//! of commands, the global options, and the usage and options of each command.
//! The test here builds every block from the parser and fails if the page
//! differs, or if a command has no section. With `ACETONE_BLESS=1` in the
//! environment it writes the blocks instead.

use clap::builder::StyledStr;
use clap::{Arg, Command, CommandFactory};

use crate::cli::Cli;

const PAGE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/manual/src/reference/cli.md"
);
const END: &str = "<!-- end generated -->";

/// The parser, with what it fills in for itself (usage, global options) there.
fn parser() -> Command {
    let mut root = Cli::command();
    root.build();
    root
}

/// Every command that can be run, in the order `--help` lists them, under the
/// words that run it: `schema`, then `schema apply`.
fn commands(parent: &Command, words: &str, found: &mut Vec<(String, Command)>) {
    for command in parent.get_subcommands() {
        if command.get_name() == "help" {
            continue;
        }
        let words = format!("{words} {}", command.get_name());
        let words = words.trim_start();
        if !command.is_subcommand_required_set() {
            found.push((words.to_owned(), command.clone()));
        }
        commands(command, words, found);
    }
}

fn all_commands(root: &Command) -> Vec<(String, Command)> {
    let mut found = Vec::new();
    commands(root, "", &mut found);
    found
}

/// The groups at the foot of `acetone --help`: a name, and its commands.
fn groups(root: &Command) -> Vec<(String, Vec<String>)> {
    let foot = root.get_after_help().expect("a footer").to_string();
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    let lines = foot.lines().skip_while(|l| *l != "Command groups:").skip(1);
    for line in lines.take_while(|l| !l.is_empty()) {
        let (name, names) = line.split_at(16);
        if !name.trim().is_empty() {
            groups.push((name.trim().to_owned(), Vec::new()));
        }
        let (_, listed) = groups.last_mut().expect("a group");
        let names = names.split(',').map(str::trim).filter(|n| !n.is_empty());
        listed.extend(names.map(str::to_owned));
    }
    groups
}

/// Help text on one line, with `<` escaped where Markdown would take it for a
/// tag, that is, outside backticks.
fn prose(help: &StyledStr) -> String {
    let help = help.to_string();
    let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut in_code = false;
    let mut out = String::new();
    for c in help.chars() {
        in_code ^= c == '`';
        match c {
            '<' if !in_code => out.push_str("&lt;"),
            c => out.push(c),
        }
    }
    let ended = out.ends_with(['.', '!', '?']);
    out + if ended { "" } else { "." }
}

fn item(arg: &Arg) -> String {
    let values = || {
        let names = arg.get_value_names().unwrap_or_default();
        names.iter().map(|n| format!("<{n}>")).collect::<Vec<_>>()
    };
    let mut name = match (arg.get_short(), arg.get_long()) {
        (Some(short), Some(long)) => format!("-{short}, --{long}"),
        (None, Some(long)) => format!("--{long}"),
        (_, None) => values().join(" "),
    };
    if arg.get_long().is_some() && arg.get_action().takes_values() {
        name = format!("{name} {}", values().join(" "));
    }
    let help = arg.get_long_help().or(arg.get_help());
    let help = help.unwrap_or_else(|| panic!("{name} has no help"));
    let mut line = format!("- `{name}`: {}", prose(help));
    if arg.get_id() == "json" && line.contains("machine-readable JSON.") {
        line = format!("- `{name}`: Print [JSON](#--json).");
    }
    if arg.get_action().takes_values() {
        let code = |values: Vec<String>| {
            let values: Vec<_> = values.iter().map(|v| format!("`{v}`")).collect();
            values.join(", ")
        };
        let possible = arg.get_possible_values();
        if !possible.is_empty() {
            let possible = possible.iter().map(|v| v.get_name().to_owned());
            line += &format!(" One of {}.", code(possible.collect()));
        }
        let default = arg.get_default_values();
        if !default.is_empty() {
            let default = default.iter().map(|v| v.to_string_lossy().into_owned());
            line += &format!(" Default: {}.", code(default.collect()));
        }
    }
    line
}

/// What the block called `name` holds.
fn block(root: &Command, all: &[(String, Command)], name: &str) -> String {
    let lines: Vec<String> = match name {
        "commands" => {
            let mut lines = vec!["| Group | Commands |".to_owned(), "|---|---|".to_owned()];
            for (group, names) in groups(root) {
                let of_group =
                    |words: &str| names.iter().any(|n| words.split(' ').next() == Some(n));
                let links = all.iter().filter(|(words, _)| of_group(words));
                let links =
                    links.map(|(w, _)| format!("[`{w}`](#acetone-{})", w.replace(' ', "-")));
                let links: Vec<_> = links.collect();
                lines.push(format!("| {group} | {} |", links.join(", ")));
            }
            lines
        }
        "global options" => {
            let global = root.get_arguments().filter(|a| a.is_global_set());
            global.map(item).collect()
        }
        words => {
            let found = all.iter().find(|(w, _)| w == words);
            let (_, command) = found.unwrap_or_else(|| panic!("no command `{words}`"));
            let usage = command.clone().render_usage().to_string();
            let usage = usage.strip_prefix("Usage: ").expect("a usage line");
            let mut lines = vec!["```text".to_owned(), usage.to_owned(), "```".to_owned()];
            let aliases: Vec<_> = command.get_visible_aliases().collect();
            if !aliases.is_empty() {
                lines.push(String::new());
                lines.push(format!("Also `acetone {}`.", aliases.join("`, `acetone ")));
            }
            let own = |a: &&Arg| !a.is_global_set() && !a.is_hide_set() && a.get_id() != "help";
            let (first, then): (Vec<_>, Vec<_>) = command
                .get_arguments()
                .filter(own)
                .partition(|a| a.is_positional());
            let items: Vec<_> = first.into_iter().chain(then).map(item).collect();
            if !items.is_empty() {
                lines.push(String::new());
                lines.extend(items);
            }
            lines
        }
    };
    lines.join("\n")
}

/// `page` with every block written anew, and the names of the blocks.
fn regenerate(page: &str, root: &Command) -> (String, Vec<String>) {
    let all = all_commands(root);
    let (mut out, mut names) = (String::new(), Vec::new());
    let mut rest = page;
    while let Some(at) = rest.find("<!-- generated: ") {
        let opened = at + rest[at..].find(" -->").expect("the marker ends") + " -->".len();
        let name = &rest[at + "<!-- generated: ".len()..opened - " -->".len()];
        let end = opened + rest[opened..].find(END).expect("the block ends");
        out += &rest[..opened];
        out += &format!("\n\n{}\n\n", block(root, &all, name));
        names.push(name.to_owned());
        rest = &rest[end..];
    }
    (out + rest, names)
}

#[test]
fn the_reference_has_every_command_as_the_parser_has_it() {
    let root = parser();
    let page = std::fs::read_to_string(PAGE).expect("the reference");
    let (fresh, blocks) = regenerate(&page, &root);

    // One section for each command, in the order of `--help`, whose block is
    // its own.
    let mut expected = vec!["commands".to_owned(), "global options".to_owned()];
    expected.extend(all_commands(&root).into_iter().map(|(words, _)| words));
    assert_eq!(blocks, expected, "the generated blocks of {PAGE}");
    for words in &expected[2..] {
        let section = format!("\n### `acetone {words}`\n\n<!-- generated: {words} -->\n");
        assert!(page.contains(&section), "{PAGE} has no {section}");
    }

    if std::env::var_os("ACETONE_BLESS").is_some() {
        std::fs::write(PAGE, fresh).expect("write the reference");
        return;
    }
    let differ = page.lines().zip(fresh.lines()).find(|(a, b)| a != b);
    assert!(
        page == fresh,
        "the manual's command reference is out of date, first at {differ:?}: \
         run `ACETONE_BLESS=1 cargo test -p acetone-cli reference` and commit it"
    );
}

/// The footer lists each command once, in the order `--help` does.
#[test]
fn the_help_groups_hold_every_command() {
    let root = parser();
    let listed = groups(&root).into_iter().flat_map(|(_, names)| names);
    let names = root.get_subcommands().map(|c| c.get_name().to_owned());
    assert_eq!(
        listed.collect::<Vec<_>>(),
        names.filter(|n| n != "help").collect::<Vec<_>>()
    );
}
