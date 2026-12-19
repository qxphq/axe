//! The clipboard and the host's selection. A drag made in the transcript is
//! axe's own: the screen keeps its rows, reads the cells the drag crossed and
//! puts them on the clipboard. What axe did not select — a selection the
//! terminal or the multiplexer in front of it owns — it cannot see, so `Alt+Q`
//! asks the tools the machine carries and takes the newest answer, as a
//! blockquote the user answers under.

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::mpsc;

use crate::ui;

/// A selection is quoted on one line, so a runaway answer (a whole file copied
/// by mistake) is cut before it reaches the prompt.
const MAX: usize = 4000;

/// The commands that report the current selection, newest first: a multiplexer
/// copied the selection itself, so its buffer is the one the user just made,
/// and the system's primary selection is what a plain terminal leaves.
fn sources() -> Vec<(&'static str, &'static [&'static str])> {
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let mut out = Vec::new();
    if set("TMUX") {
        out.push(("tmux", &["show-buffer"] as &[&str]));
    }
    if set("WAYLAND_DISPLAY") {
        out.push(("wl-paste", &["--primary", "--no-newline"]));
    }
    if set("DISPLAY") {
        out.push(("xclip", &["-o", "-selection", "primary"]));
        out.push(("xsel", &["-o", "-p"]));
    }
    // macOS has no primary selection: Cmd+C is the selection, and pbpaste is
    // the only tool that answers.
    if cfg!(target_os = "macos") {
        out.push(("pbpaste", &[]));
    }
    out
}

/// Alt+Q: the selection as a blockquote at the cursor, on the line the user
/// answers under. A drag in the transcript is axe's own selection and is
/// quoted as it stands; anything else is the host's, asked for by name. The
/// quote is a pointer to text the model already has, so quoting a passage
/// costs a line rather than the passage.
pub(crate) fn quote(screen: &mut ui::Screen) {
    let selected = screen.copied().map(str::to_string);
    put(screen, selected.or_else(selection));
}

/// The commands that take a selection, in the order the sources report one: a
/// multiplexer keeps its own buffer, and the system clipboard is what a plain
/// terminal has.
fn sinks() -> Vec<(&'static str, &'static [&'static str])> {
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let mut out = Vec::new();
    if set("TMUX") {
        out.push(("tmux", &["load-buffer", "-"] as &[&str]));
    }
    if set("WAYLAND_DISPLAY") {
        out.push(("wl-copy", &[] as &[&str]));
    }
    if set("DISPLAY") {
        out.push(("xclip", &["-i", "-selection", "clipboard"]));
        out.push(("xsel", &["-i", "-b"]));
    }
    if cfg!(target_os = "macos") {
        out.push(("pbcopy", &[]));
    }
    out
}

/// Put a selection on the clipboard, through the first tool that takes it. All
/// of it — the write, the wait for the tool to answer, and the next tool when
/// one fails — runs on a thread of its own: a tool that stalls must never hold
/// up the screen. When none of them takes it, the reason goes back to the
/// screen's channel.
pub(crate) fn copy(text: &str, done: mpsc::Sender<String>) {
    let text = text.to_string();
    std::thread::spawn(move || {
        let sinks = sinks();
        if sinks
            .iter()
            .any(|(program, args)| send(&text, program, args))
        {
            return;
        }
        let why = if sinks.is_empty() {
            "clipboard: nothing here takes a selection (tmux, wl-copy, xclip, xsel, pbcopy)"
                .to_string()
        } else {
            let tried: Vec<&str> = sinks.iter().map(|(name, _)| *name).collect();
            format!("clipboard: none of {} took the selection", tried.join(", "))
        };
        let _ = done.send(why);
    });
}

/// One tool, one try: the text down its stdin, then its exit status. A tool
/// that forks to serve the clipboard answers the wait at once, and one that
/// fails asynchronously — a dead display — answers it too, which is what
/// spawn success alone would not have told.
fn send(text: &str, program: &str, args: &[&str]) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let wrote = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
    if !wrote {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    }
    child.wait().is_ok_and(|status| status.success())
}

/// What a press is worth, split from the asking so both outcomes stand on
/// their own: text lands on the line with the cursor under it, and nothing at
/// all says so and leaves the line as it was.
fn put(screen: &mut ui::Screen, selection: Option<String>) {
    let quoted = selection.map(|text| elide(&text)).unwrap_or_default();
    // A selection of nothing but fence lines is no passage to quote, and
    // neither is no selection at all.
    if quoted.is_empty() {
        screen.output("Alt+Q: nothing selected\n");
        return;
    }
    screen.insert_text(&format!("> {quoted}\n"));
}

/// A passage as a pointer the model can find in its own reply: the passage
/// itself when it fits one line, otherwise its first and last words with `…`
/// between them. Both ends stay substrings of what the model wrote, so a quote
/// costs a dozen tokens instead of a copy of the passage.
fn elide(block: &str) -> String {
    const LIMIT: usize = 48;
    // A fence is structure, not words: the passage starts inside it.
    let words: Vec<&str> = block
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("```") && !line.starts_with("~~~"))
        .collect();
    let (Some(first), Some(last)) = (words.first(), words.last()) else {
        return String::new();
    };
    let (first, last) = (*first, *last);
    if first == last {
        return if first.chars().count() <= LIMIT {
            first.to_string()
        } else {
            format!("{}…", cut(first, LIMIT))
        };
    }
    format!(
        "{}…{}",
        cut(first, LIMIT * 2 / 3),
        cut_tail(last, LIMIT / 3)
    )
}

/// The first `chars` characters of `text`, from a whole word where one is there.
fn cut(text: &str, chars: usize) -> &str {
    let Some((at, _)) = text.char_indices().nth(chars) else {
        return text;
    };
    let head = text[..at].trim_end();
    // A cut mid-word reads like a typo: the rest of that word goes too.
    if head.len() == at && !text[at..].starts_with(char::is_whitespace) {
        return head.rsplit_once(' ').map_or(head, |(whole, _)| whole);
    }
    head
}

/// The last `chars` characters of `text`, from a whole word where one is there.
fn cut_tail(text: &str, chars: usize) -> &str {
    let count = text.chars().count();
    if count <= chars {
        return text;
    }
    let at = text
        .char_indices()
        .nth(count - chars)
        .map_or(0, |(at, _)| at);
    let tail = text[at..].trim_start();
    // A cut mid-word reads like a typo: the rest of that word goes too.
    match tail.find(' ') {
        Some(space) => tail[space + 1..].trim_start(),
        None => tail,
    }
}

/// The selection as the host reports it, trimmed and capped. `None` when no
/// tool answers — no multiplexer, no clipboard, or nothing selected.
pub(crate) fn selection() -> Option<String> {
    ask(&sources())
}

/// Walk the candidates until one answers with text. A tool that is not
/// installed, that fails, or that reports an empty selection is the next one's
/// turn: a terminal with nothing to hand over must not keep an old copy alive.
fn ask(candidates: &[(&str, &[&str])]) -> Option<String> {
    for (program, args) in candidates {
        let Ok(out) = Command::new(program)
            .args(*args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let text = text.trim();
        if !text.is_empty() {
            return Some(cap(text));
        }
    }
    None
}

/// The first `MAX` characters, cut where no character straddles the cut.
fn cap(text: &str) -> String {
    match text.char_indices().nth(MAX) {
        Some((at, _)) => text[..at].to_string(),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A press quotes where the cursor was and leaves it on the line under the
    /// quote, which is where the words go.
    #[test]
    fn a_press_quotes_the_selection_and_leaves_the_cursor_under_it() {
        let mut screen = ui::Screen::test_screen(40, 10);
        screen.insert_text("why ");
        put(&mut screen, Some("the flake reads Cargo.toml".into()));
        assert_eq!(screen.take(), "why > the flake reads Cargo.toml\n");
    }

    /// Nothing to quote — no tool answered, or the answer was a bare fence —
    /// leaves the line alone and says so.
    #[test]
    fn a_press_with_nothing_to_quote_says_so_and_leaves_the_line() {
        for selection in [None, Some("```\n```".to_string())] {
            let mut screen = ui::Screen::test_screen(40, 10);
            screen.insert_text("typed");
            put(&mut screen, selection);
            assert_eq!(screen.take(), "typed", "the line is untouched");
            let rows = screen.transcript();
            assert!(
                rows.iter().any(|row| row.contains("Alt+Q: nothing")),
                "{rows:?}"
            );
        }
    }

    #[test]
    fn the_first_tool_that_answers_is_the_selection() {
        let missing = ("axe-no-such-clipboard-tool", &[] as &[&str]);
        let failing = ("false", &[] as &[&str]);
        let empty = ("sh", &["-c", "printf ' \\n \\n'"] as &[&str]);
        let real = ("sh", &["-c", "printf '\\n a quoted  line \\n'"] as &[&str]);
        // Missing, failing and silent tools are passed over; the words keep
        // their inner spacing and lose their edges.
        assert_eq!(
            ask(&[missing, failing, empty, real]).as_deref(),
            Some("a quoted  line")
        );
        assert_eq!(ask(&[missing, failing, empty]), None);
        assert_eq!(ask(&[]), None);
    }

    #[test]
    fn a_quote_costs_a_line_not_a_copy() {
        assert_eq!(
            elide("Tests go in src/ui.rs next to the layout."),
            "Tests go in src/ui.rs next to the layout."
        );
        let long = "The flake reads Cargo.toml's version so that the banner and --version \
                    cannot drift apart, which is the whole point of one version in one file.";
        let quoted = elide(long);
        assert!(quoted.contains('…'), "{quoted}");
        let (head, tail) = quoted.split_once('…').unwrap();
        assert!(long.starts_with(head.trim_end()), "{head}");
        assert!(long.ends_with(tail.trim_start()), "{tail}");
        // A block of several lines is quoted by its ends.
        let block = "first line of the code\nlet x = 1;\nlast line here";
        let quoted = elide(block);
        assert!(quoted.starts_with("first line"), "{quoted}");
        assert!(quoted.ends_with("last line here"), "{quoted}");
        // A fenced block is quoted from inside the fence.
        let code = "```\nlet a = 1;\nlet b = 2;\n```";
        assert_eq!(elide(code), "let a = 1;…let b = 2;");
        assert_eq!(elide("```\n```"), "");
        // A cut that lands inside a word drops that word rather than half of
        // it: the two ends are found, not read.
        assert_eq!(
            elide("Tests go in src/ui.rs next to the layout and more words here"),
            "Tests go in src/ui.rs next to the layout and…"
        );
        // A single line too long for the frame keeps its start and says so.
        let wide = "x".repeat(200);
        assert_eq!(elide(&wide).chars().last(), Some('…'));
        // Multi-byte text is cut on a boundary, never inside a char.
        let unicode = "→ ".repeat(60);
        assert!(elide(&unicode).is_char_boundary(0));
    }

    #[test]
    fn a_huge_selection_is_cut_on_a_character_boundary() {
        let long = "→".repeat(MAX + 10);
        let cut = cap(&long);
        assert_eq!(cut.chars().count(), MAX);
        assert!(cut.chars().all(|c| c == '→'));
    }
}
