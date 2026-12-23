//! Path completion for the prompt: the token at the cursor, listed against the
//! working directory as whole lines. The candidates replace the line the
//! prompt already has, so the existing list and its marker need to know
//! nothing about spans.
//!
//! `@` starts a path and stays on the candidates, so a Tab into a directory
//! keeps listing it: the list is open while the token carries the `@`. Enter
//! takes the marked path and drops the `@` (`ui` does that), so what lands on
//! the line is the path the model should read, not a sigil it has to interpret.
//!
//! Without `@` only the line's first token completes, and only when it is a
//! path — `~`, `/`, `.`, or anything with a `/`. A path in the middle of a
//! message is prose the user is writing, not a filename to finish: `/etc/nix`
//! in a sentence is not the completion's business, and a keystroke must not
//! read a directory to find that out.

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};

/// Candidates listed at most: a directory of thousands is a prompt, not a list.
const LIMIT: usize = 100;

/// The lines Tab can put on the prompt for `line` at `cursor`, a char index.
pub fn paths(line: &str, cursor: usize) -> Vec<String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let home = std::env::var_os("HOME").map(PathBuf::from);
    paths_in(line, cursor, &cwd, home.as_deref())
}

fn paths_in(line: &str, cursor: usize, cwd: &Path, home: Option<&Path>) -> Vec<String> {
    // The token is the run of non-space the cursor is in or next to, found on
    // the string's own bytes: a keystroke must not copy the whole line first.
    let at = line
        .char_indices()
        .nth(cursor)
        .map(|(i, _)| i)
        .unwrap_or(line.len());
    let start = line[..at]
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let end = line[at..]
        .char_indices()
        .find(|(_, c)| c.is_whitespace())
        .map(|(i, _)| at + i)
        .unwrap_or(line.len());
    let word = &line[start..end];
    let forced = word.starts_with('@');
    let token = word.strip_prefix('@').unwrap_or(word);
    // A path is asked for with `@` anywhere, or by opening the line with one:
    // prose that happens to hold a slash is a message, not a filename.
    if !forced && (token.is_empty() || start > 0 || !path_like(token)) {
        return Vec::new();
    }
    let head = &line[..start];
    let tail = &line[end..];
    let sigil = if forced { "@" } else { "" };
    let found = match token {
        // A bare `~` is the home directory itself: the rest is typed inside it.
        "~" => vec!["~/".to_string()],
        _ => list(token, cwd, home),
    };
    found
        .into_iter()
        .map(|path| format!("{head}{sigil}{path}{tail}"))
        .collect()
}

/// Whether the line's first token asks for a path rather than being prose.
fn path_like(token: &str) -> bool {
    token.starts_with('~')
        || token.starts_with('/')
        || token.starts_with('.')
        || token.contains('/')
}

/// The entries under `token`'s directory that start with its last segment.
/// Directories come first and carry the `/` that keeps the list going.
fn list(token: &str, cwd: &Path, home: Option<&Path>) -> Vec<String> {
    let (shown, base) = match token.rfind('/') {
        Some(at) => (&token[..=at], &token[at + 1..]),
        // `..` is the parent as a path of its own: the entries are listed
        // under `../`, not filtered by a name no entry has.
        None if token == ".." => ("../", ""),
        None => ("", token),
    };
    let Ok(entries) = fs::read_dir(resolve(shown, cwd, home)) else {
        return Vec::new();
    };
    // The sort key is folded once per entry, not once per comparison: a
    // directory of thousands is a prompt, and this runs on every Tab.
    let mut matches: Vec<(bool, String, String)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        // Dotfiles are noise until the base itself asks for one.
        if !name.starts_with(base) || (name.starts_with('.') && !base.starts_with('.')) {
            continue;
        }
        matches.push((is_dir(&entry), name.to_lowercase(), name.to_string()));
    }
    matches.sort_by(order);
    matches.truncate(LIMIT);
    matches
        .into_iter()
        .map(|(is_dir, _, name)| format!("{shown}{name}{}", if is_dir { "/" } else { "" }))
        .collect()
}

/// The list's order: a directory before a file, then the folded name, then the
/// exact spelling, which breaks a tie like `B.txt` and `b.txt` without letting
/// the folded key shuffle it.
fn order(a: &(bool, String, String), b: &(bool, String, String)) -> Ordering {
    b.0.cmp(&a.0)
        .then_with(|| a.1.cmp(&b.1))
        .then_with(|| a.2.cmp(&b.2))
}

/// Whether the entry is a directory, following a symlink the way a `cd` would.
/// `file_type` is what the directory listing already knows; `metadata` is one
/// syscall per entry and only a link needs it.
fn is_dir(entry: &fs::DirEntry) -> bool {
    match entry.file_type() {
        Ok(kind) if kind.is_symlink() => fs::metadata(entry.path())
            .map(|meta| meta.is_dir())
            .unwrap_or(false),
        Ok(kind) => kind.is_dir(),
        Err(_) => false,
    }
}

/// What `shown` names on disk. The written form keeps `~/` as typed; only the
/// lookup expands it.
fn resolve(shown: &str, cwd: &Path, home: Option<&Path>) -> PathBuf {
    if let Some(rest) = shown.strip_prefix("~/") {
        if let Some(home) = home {
            return home.join(rest);
        }
    }
    if shown.starts_with('/') {
        return PathBuf::from(shown);
    }
    cwd.join(shown)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("axe-test-paths-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("docs")).unwrap();
        fs::write(dir.join("src/ui.rs"), "").unwrap();
        fs::write(dir.join("src/app.rs"), "").unwrap();
        fs::write(dir.join("README.md"), "").unwrap();
        fs::write(dir.join(".hidden"), "").unwrap();
        dir
    }

    #[test]
    fn a_bare_parent_segment_lists_the_parent_directory() {
        let dir = tree("parent");
        let lines = paths_in("..", 2, &dir.join("src"), None);
        let names: Vec<&str> = lines
            .iter()
            .map(|line| line.trim_start_matches("../"))
            .collect();
        assert!(names.contains(&"src/"), "{lines:?}");
        assert!(names.contains(&"README.md"), "{lines:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_token_lists_its_directory_with_directories_first() {
        let dir = tree("list");
        assert_eq!(paths_in("src/ui", 6, &dir, None), vec!["src/ui.rs"]);
        assert_eq!(
            paths_in("@s", 2, &dir, None),
            vec!["@src/".to_string()],
            "a bare name completes after @, and a directory keeps the list going"
        );
        assert_eq!(
            paths_in("@", 1, &dir, None),
            vec![
                "@docs/".to_string(),
                "@src/".to_string(),
                "@README.md".to_string()
            ],
            "the @ stays on the token until Enter takes the path"
        );
        // Several matches stay in name order.
        let all = paths_in("src/", 4, &dir, None);
        assert_eq!(all, vec!["src/app.rs".to_string(), "src/ui.rs".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hidden_entries_only_appear_when_asked_for() {
        let dir = tree("hidden");
        assert_eq!(paths_in(".h", 2, &dir, None), vec![".hidden"]);
        assert!(!paths_in("@", 1, &dir, None)
            .iter()
            .any(|path| path.contains(".hidden")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn absolute_and_home_paths_work() {
        let dir = tree("absolute");
        let absolute = format!("{}/src/", dir.display());
        let end = absolute.chars().count();
        assert_eq!(
            paths_in(&absolute, end, Path::new("/"), None),
            vec![format!("{absolute}app.rs"), format!("{absolute}ui.rs")]
        );
        assert_eq!(paths_in("~", 1, &dir, Some(&dir)), vec!["~/"]);
        assert_eq!(
            paths_in("~/src/a", 7, &dir, Some(&dir)),
            vec!["~/src/app.rs"]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_token_keeps_the_line_around_it() {
        let dir = tree("around");
        // The line opens with the token: the cursor sits inside `src/ui` and
        // what follows it survives.
        assert_eq!(paths_in("src/ui now", 6, &dir, None), vec!["src/ui.rs now"]);
        // Elsewhere the `@` is what asks for a path, and it works mid-sentence.
        assert_eq!(
            paths_in("cp @src/ui now", 10, &dir, None),
            vec!["cp @src/ui.rs now"]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A slash in a message is prose: the completion leaves the line alone and
    /// never reads a directory to find that out.
    #[test]
    fn a_path_in_the_middle_of_a_message_is_prose() {
        let dir = tree("prose");
        for (line, cursor) in [
            ("look at src/ui", 14),
            ("look at /etc/nix", 16),
            ("look at ./x", 11),
            ("home is ~", 9),
            // A first token is only a path when it looks like one.
            ("hello", 5),
            // A missing directory is empty, not a panic.
            ("nope/x", 6),
            ("", 0),
        ] {
            assert!(
                paths_in(line, cursor, &dir, Some(&dir)).is_empty(),
                "{line:?} is not a completion"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_sort_case_insensitively_with_the_spelling_breaking_ties() {
        let dir = std::env::temp_dir().join(format!("axe-test-sort-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a_dir")).unwrap();
        for name in ["b.txt", "A.txt", "c.txt"] {
            fs::write(dir.join(name), "").unwrap();
        }
        // Directories first, then the folded name: `A` sorts before `b`.
        assert_eq!(
            paths_in("@", 1, &dir, None),
            vec![
                "@a_dir/".to_string(),
                "@A.txt".to_string(),
                "@b.txt".to_string(),
                "@c.txt".to_string(),
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The exact-spelling tiebreak on the order itself: a case-insensitive
    /// volume cannot hold `B.txt` beside `b.txt`, so a fixture that does would
    /// test the filesystem, not the sort.
    #[test]
    fn the_folded_key_breaks_a_tie_by_spelling() {
        let mut entries = [
            (false, "b.txt".to_string(), "b.txt".to_string()),
            (false, "b.txt".to_string(), "B.txt".to_string()),
            (true, "a_dir".to_string(), "a_dir".to_string()),
        ];
        entries.sort_by(order);
        let names: Vec<&str> = entries.iter().map(|(_, _, name)| name.as_str()).collect();
        assert_eq!(names, ["a_dir", "B.txt", "b.txt"]);
    }

    #[test]
    fn a_symlinked_directory_keeps_its_slash() {
        let dir = std::env::temp_dir().join(format!("axe-test-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("real")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        assert_eq!(
            paths_in("@", 1, &dir, None),
            vec!["@link/".to_string(), "@real/".to_string()],
            "a link to a directory is one"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_list_is_capped() {
        let dir = tree("cap");
        for i in 0..150 {
            fs::write(dir.join(format!("file{i:03}")), "").unwrap();
        }
        let found = paths_in("@file", 5, &dir, None);
        assert_eq!(found.len(), LIMIT);
        let _ = fs::remove_dir_all(&dir);
    }
}
