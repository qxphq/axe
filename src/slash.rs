//! Slash-command completion: what can follow each command, from a snapshot of
//! the session. The screen asks the caller's closure for candidates, so this
//! module never touches the terminal, the filesystem or a registry.

/// The commands, in the order the menu lists them. `/skill:<name>` follows,
/// from the snapshot.
pub(crate) const COMMANDS: &[&str] = &[
    "/compact",
    "/exit",
    "/explore",
    "/help",
    "/mcp",
    "/model",
    "/new",
    "/provider",
    "/quit",
    "/sessions",
    "/skills",
    "/thinking",
    "/thoughts",
];

/// `/mcp`'s subcommands, in the order the menu lists them.
const MCP_VERBS: &[&str] = &["load", "add", "remove", "forget", "list", "help"];

/// The flags `/mcp add` takes, in the order the menu lists them.
const MCP_ADD_FLAGS: &[&str] = &[
    "--project",
    "--replace",
    "--no-autoload",
    "--url",
    "--timeout",
    "--env",
    "--header",
];

/// What the session can offer at completion time: model specs, thinking
/// levels, skill names, and the configured MCP servers with whether each is
/// running.
#[derive(Default)]
pub struct Snapshot {
    pub models: Vec<String>,
    pub thinking: Vec<String>,
    pub skills: Vec<String>,
    pub mcp: Vec<(String, bool)>,
}

/// The full-line candidates for `line` with the cursor at its end. A bare
/// command name is matched fuzzily — the typed characters in order, gaps
/// allowed — in table order with a prefix first; an argument is a
/// case-insensitive substring match, prefix hits first, and only the menu its
/// command opens is listed — a flag (`-g`, `--at`) only once the argument being
/// typed has opened with `-`.
pub fn complete(line: &str, cursor: usize, snap: &Snapshot) -> Vec<String> {
    if cursor != line.chars().count() || !line.starts_with('/') {
        return Vec::new();
    }
    let Some((cmd, rest)) = line.split_once(char::is_whitespace) else {
        return ranked(line, names(snap));
    };
    // A path is not a command: a second `/` in the first word settles it.
    if cmd[1..].contains('/') {
        return Vec::new();
    }
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    let typing = !rest.is_empty() && !rest.ends_with(char::is_whitespace);
    let (base, partial) = if typing {
        (&tokens[..tokens.len() - 1], tokens[tokens.len() - 1])
    } else {
        (&tokens[..], "")
    };
    let words: Vec<String> = match cmd {
        "/mcp" => mcp_words(base, snap),
        "/model" => scope_words(base, &snap.models),
        "/thinking" => scope_words(base, &snap.thinking),
        "/compact" => compact_words(base),
        "/explore" => match base {
            [] => vec!["on".to_string(), "off".to_string()],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let head = if base.is_empty() {
        cmd.to_string()
    } else {
        format!("{} {}", cmd, base.join(" "))
    };
    let folded = partial.to_lowercase();
    let mut words: Vec<String> = words
        .into_iter()
        // A flag is offered once the word being typed has opened with `-`: an
        // empty argument lists choices, never a flag nobody asked for, and a
        // word opened with `-` lists flags and nothing else.
        .filter(|word| {
            word.to_lowercase().contains(&folded)
                && word.starts_with('-') == partial.starts_with('-')
        })
        .collect();
    words.sort_by_key(|word| !word.to_lowercase().starts_with(&folded));
    words
        .into_iter()
        .map(|word| format!("{head} {word}"))
        .collect()
}

/// The candidates after a command that takes `-g`/`--global` and a value: the
/// flags and the values on the first word, the values alone after the flag.
fn scope_words(base: &[&str], values: &[String]) -> Vec<String> {
    if base.is_empty() {
        let mut words: Vec<String> = ["-g", "--global"].iter().map(|f| f.to_string()).collect();
        words.extend(values.iter().cloned());
        words
    } else if base.len() == 1 && matches!(base[0], "-g" | "--global") {
        values.to_vec()
    } else {
        Vec::new()
    }
}

/// `/compact --at N`: the flag comes first, offered once `-` is typed; the
/// number is typed, not listed.
fn compact_words(base: &[&str]) -> Vec<String> {
    match base {
        [] => vec!["--at".to_string()],
        _ => Vec::new(),
    }
}

fn mcp_words(base: &[&str], snap: &Snapshot) -> Vec<String> {
    match base {
        // `/mcp <name>` shows one server; the verbs come first so Enter on an
        // empty argument picks an action, not a name.
        [] => MCP_VERBS
            .iter()
            .map(|verb| verb.to_string())
            .chain(snap.mcp.iter().map(|(name, _)| name.clone()))
            .collect(),
        ["load"] => snap
            .mcp
            .iter()
            .filter(|(_, running)| !running)
            .map(|(name, _)| name.clone())
            .collect(),
        ["remove"] => snap.mcp.iter().map(|(name, _)| name.clone()).collect(),
        ["add"] => MCP_ADD_FLAGS.iter().map(|flag| flag.to_string()).collect(),
        _ => Vec::new(),
    }
}

fn names(snap: &Snapshot) -> Vec<String> {
    let mut out: Vec<String> = COMMANDS.iter().map(|cmd| cmd.to_string()).collect();
    out.extend(snap.skills.iter().map(|name| format!("/skill:{name}")));
    out
}

/// Fuzzy matches in table order, with what was typed as a prefix first: `/t`
/// marks `/thinking`, not `/compact`, and Enter runs the marked row.
fn ranked(typed: &str, names: Vec<String>) -> Vec<String> {
    let mut found: Vec<String> = names
        .into_iter()
        .filter(|name| fuzzily(typed, name))
        .collect();
    found.sort_by_key(|name| !name.starts_with(typed));
    found
}

/// Whether `pattern`'s characters appear in `line` in that order, gaps
/// allowed.
fn fuzzily(pattern: &str, line: &str) -> bool {
    let mut rest = line.chars();
    pattern.chars().all(|want| rest.any(|have| have == want))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap() -> Snapshot {
        Snapshot {
            models: vec!["mock/big".into(), "mock/small".into()],
            thinking: vec!["low".into(), "high".into()],
            skills: vec!["demo".into(), "ship".into()],
            mcp: vec![
                ("alpha".into(), true),
                ("beta".into(), false),
                ("gamma".into(), false),
            ],
        }
    }

    fn at(line: &str) -> Vec<String> {
        complete(line, line.chars().count(), &snap())
    }

    #[test]
    fn a_bare_name_lists_commands_and_skills() {
        let all = at("/");
        assert!(all.contains(&"/mcp".to_string()));
        assert!(all.contains(&"/skill:demo".to_string()));
        // Prefix hits keep the table's order; `/skills` is before the skills.
        assert_eq!(at("/sk"), vec!["/skills", "/skill:demo", "/skill:ship"]);
        assert_eq!(at("/skill:"), vec!["/skill:demo", "/skill:ship"]);
        assert_eq!(at("/model"), vec!["/model"]);
    }

    #[test]
    fn a_command_matches_its_characters_in_order() {
        assert_eq!(at("/mdl"), vec!["/model"], "gaps are allowed");
        assert!(complete("/ldm", 4, &Snapshot::default()).is_empty());
        // A typed prefix outranks a fuzzy match.
        assert_eq!(at("/t").first().map(String::as_str), Some("/thinking"));
        assert_eq!(at("/m").first().map(String::as_str), Some("/mcp"));
        assert_eq!(at("/e").first().map(String::as_str), Some("/exit"));
    }

    #[test]
    fn mcp_opens_verbs_then_names_and_each_verb_its_own_set() {
        let first = at("/mcp ");
        assert_eq!(
            first,
            vec![
                "/mcp load",
                "/mcp add",
                "/mcp remove",
                "/mcp forget",
                "/mcp list",
                "/mcp help",
                "/mcp alpha",
                "/mcp beta",
                "/mcp gamma",
            ]
        );
        assert_eq!(
            at("/mcp l"),
            vec!["/mcp load", "/mcp list", "/mcp help", "/mcp alpha"]
        );
        // Only a server that is not running can be loaded; a failed one can.
        assert_eq!(at("/mcp load "), vec!["/mcp load beta", "/mcp load gamma"]);
        assert_eq!(at("/mcp load b"), vec!["/mcp load beta"]);
        assert_eq!(
            at("/mcp remove "),
            vec!["/mcp remove alpha", "/mcp remove beta", "/mcp remove gamma"]
        );
        // A flag is offered once the `-` opens it, not on an empty argument.
        assert!(at("/mcp add ").is_empty());
        assert_eq!(
            at("/mcp add -"),
            vec![
                "/mcp add --project",
                "/mcp add --replace",
                "/mcp add --no-autoload",
                "/mcp add --url",
                "/mcp add --timeout",
                "/mcp add --env",
                "/mcp add --header",
            ]
        );
        assert_eq!(at("/mcp add --"), at("/mcp add -"));
        // A command or name already given takes no further candidates.
        assert!(at("/mcp load beta ").is_empty());
        assert!(at("/mcp list ").is_empty());
        assert!(at("/mcp alpha ").is_empty());
    }

    #[test]
    fn model_and_thinking_complete_the_flag_and_their_values() {
        assert_eq!(
            at("/model "),
            vec!["/model mock/big", "/model mock/small"],
            "no flag until it is opened with `-`"
        );
        assert_eq!(at("/model -"), vec!["/model -g", "/model --global"]);
        assert_eq!(
            at("/model --global m"),
            vec!["/model --global mock/big", "/model --global mock/small"]
        );
        assert_eq!(
            at("/model -g "),
            vec!["/model -g mock/big", "/model -g mock/small"]
        );
        assert_eq!(
            at("/model mo"),
            vec!["/model mock/big", "/model mock/small"]
        );
        assert_eq!(at("/model mock/b"), vec!["/model mock/big"]);
        assert_eq!(at("/model BIG"), vec!["/model mock/big"]);
        assert_eq!(at("/model all"), vec!["/model mock/small"]);
        assert!(at("/model mock/big ").is_empty());
        assert_eq!(at("/thinking "), vec!["/thinking low", "/thinking high"]);
        assert_eq!(
            at("/thinking -"),
            vec!["/thinking -g", "/thinking --global"]
        );
        assert_eq!(at("/thinking -g h"), vec!["/thinking -g high"]);
        assert!(at("/thinking high ").is_empty());
    }

    #[test]
    fn argument_substrings_are_case_insensitive_and_prefixes_come_first() {
        let snap = Snapshot {
            models: vec!["mock/glm".into(), "glm/mock".into(), "other".into()],
            ..Snapshot::default()
        };
        let complete_at = |line: &str| complete(line, line.chars().count(), &snap);
        assert_eq!(
            complete_at("/model GLM"),
            vec!["/model glm/mock", "/model mock/glm"]
        );
        assert_eq!(complete_at("/model mock/g"), vec!["/model mock/glm"]);
        assert!(complete_at("/model missing").is_empty());
    }

    #[test]
    fn a_dash_offers_flags_and_never_a_hyphenated_value() {
        let snap = Snapshot {
            models: vec!["mock/deepseek-v4.1-flash".into()],
            ..Snapshot::default()
        };
        let complete_at = |line: &str| complete(line, line.chars().count(), &snap);
        assert_eq!(
            complete_at("/model -"),
            vec!["/model -g", "/model --global"]
        );
        assert_eq!(
            complete_at("/model flash"),
            vec!["/model mock/deepseek-v4.1-flash"]
        );
    }

    #[test]
    fn compact_offers_the_flag_and_then_nothing() {
        assert!(at("/compact ").is_empty());
        assert_eq!(at("/compact -"), vec!["/compact --at"]);
        assert_eq!(at("/compact --"), vec!["/compact --at"]);
        assert!(at("/compact --at ").is_empty());
        assert!(at("/compact --at 3").is_empty());
    }

    #[test]
    fn free_text_and_paths_take_no_candidates() {
        assert!(at("/sessions query ").is_empty());
        assert!(at("/skill:demo ").is_empty());
        assert!(at("/provider x").is_empty());
        assert!(at("/tmp/x").is_empty());
        assert!(at("!ls ").is_empty());
        // A cursor away from the end is not completing a line.
        assert!(complete("/mcp ", 2, &snap()).is_empty());
    }
}
