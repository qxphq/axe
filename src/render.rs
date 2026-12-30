//! Transcript text: what a message, a tool call and a command look like. The
//! screen renders the same spans as cells, so the only difference between the
//! two outputs is who does the painting.
//!
//! This is the one table of what the binary itself says (`Paint`); markdown
//! owns the inline styles of model and user text.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::sync::Arc;

use serde_json::Value;

use crate::api;
use crate::text;

/// What a click on a transcript row opens in place: a title and the whole text
/// the row only showed the start of.
#[derive(Clone)]
pub struct Detail {
    pub title: String,
    pub text: String,
}

/// A style this binary uses for transcript text. Two renderers read it: the
/// screen's cells, and ANSI escapes when there is no screen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Paint {
    Plain,
    Dim,
    Cyan,
    Yellow,
    Green,
    Red,
    Magenta,
}

impl Paint {
    pub const fn style(self) -> Style {
        match self {
            Paint::Plain => Style::new(),
            Paint::Dim => Style::new().add_modifier(Modifier::DIM),
            Paint::Cyan => Style::new().fg(Color::Cyan),
            Paint::Yellow => Style::new().fg(Color::Yellow),
            Paint::Green => Style::new().fg(Color::Green),
            Paint::Red => Style::new().fg(Color::Red),
            Paint::Magenta => Style::new().fg(Color::Magenta),
        }
    }

    /// The span as ANSI, for a line written to stderr: styled and stripped
    /// when stderr is a terminal, whatever stdout is. `text::ansi` owns the
    /// codes: this says what the text is, the terminal's names say how it
    /// looks.
    pub fn ansi_err(self, text: &str) -> String {
        crate::text::ansi_err(text, self.style())
    }

    pub fn span(self, text: String) -> Span<'static> {
        Span::styled(text, self.style())
    }
}

pub(crate) fn line_of(spans: &[(Paint, String)]) -> Line<'static> {
    Line::from(
        spans
            .iter()
            .map(|(paint, text)| paint.span(text.clone()))
            .collect::<Vec<_>>(),
    )
}

pub(crate) fn plain_text(spans: &[(Paint, String)]) -> String {
    spans
        .iter()
        .map(|(_, text)| text.as_str())
        .collect::<String>()
        .trim()
        .to_string()
}

/// One row of styled spans.
pub(crate) type Row = Vec<(Paint, String)>;

// The shell glyph and its color: whether the command could change the tree.
// Cyan for one that could not — dim is the thought's color, and the two must
// not read alike — yellow for one that could, and plain when the mode it ran
// under is not known: a resumed session's calls, since the log keeps no mode.
fn shell_head(text: String, explore: Option<bool>) -> (Row, Paint) {
    let paint = match explore {
        Some(true) => Paint::Cyan,
        Some(false) => Paint::Yellow,
        None => Paint::Plain,
    };
    let row = vec![
        (Paint::Plain, "  ".to_string()),
        (paint, "▷".to_string()),
        (Paint::Plain, " ".to_string()),
        (paint, text),
    ];
    (row, paint)
}

// A shell command, the user's (`!cmd`) or the model's, on the status row's one
// line: the glyph says what runs, and the command follows it, since `bash` has
// no call syntax.
pub(crate) fn shell_line(command: &str, explore: bool) -> Row {
    shell_head(shell_text(command), Some(explore)).0
}

/// The command on one line: blank lines gone, tabs expanded, control bytes
/// dropped, and a script cut to its first row. The same reading `shell_whole`
/// gives the finished row, so a row and its click judge the same text. A
/// leading blank line would leave the row with no command.
fn shell_text(command: &str) -> String {
    let mut lines = command.lines().filter(|line| !line.trim().is_empty());
    let first = lines.next().unwrap_or("");
    let mut shown = text::displayable(&first.replace('\t', "    "));
    if lines.next().is_some() {
        shown.push('…');
    }
    text::oneline(&shown, 120)
}

/// The command as the pending row shows it, without `shell_line`'s glyph: the
/// spinner already marks the row, and a second glyph beside it says the same
/// thing twice.
pub(crate) fn shell_status(command: &str) -> String {
    plain_text(&[(Paint::Plain, shell_text(command))])
}

/// A command as the transcript shows it: blank lines dropped, tabs expanded
/// and control bytes removed, so the row and the click judge the same text.
fn shell_whole(command: &str) -> String {
    command
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| text::displayable(&line.replace('\t', "    ")))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A finished command as one row: its first line, capped, with `…` when the
/// command holds more than that. A click on the row unfolds the whole command.
pub(crate) fn shell_rows(command: &str, explore: Option<bool>) -> Vec<Row> {
    let whole = shell_whole(command);
    vec![shell_head(text::oneline(&whole, 120), explore).0]
}

/// What a click on a call's rows opens in place, and what the failure's
/// own line opens: the whole command where its row clipped it, and the
/// whole result where the call failed.
pub(crate) struct Opens {
    /// Parallel to the call's rows. Shared, so a long command or result is
    /// held once however many rows and wrapped rows point at it.
    pub rows: Vec<Option<Arc<Detail>>>,
    /// The failure's own line, when the call failed.
    pub error: Option<Arc<Detail>>,
}

/// A child session's call as rows: the glyph and what it was asked, with the
/// `bg` task it started — or, in a record written before `agent` became a bg
/// task, its model and how long it took and the start of its answer behind a
/// dim `│`.
pub(crate) fn agent_rows(run: &crate::tools::AgentRun) -> Vec<Row> {
    let paint = if run.explore {
        Paint::Cyan
    } else {
        Paint::Yellow
    };
    let mut parts = vec![text::oneline(&run.prompt, 120)];
    match run.background {
        Some(task) => parts.push(format!("background task {task}")),
        None => {
            if !run.model.is_empty() {
                parts.push(text::oneline(&run.model, 64));
            }
            parts.push(format!("{}s", run.seconds.round() as u64));
        }
    }
    let dim_row = |line: String| -> Row {
        vec![
            (Paint::Plain, "  ".to_string()),
            (Paint::Dim, "│".to_string()),
            (Paint::Plain, " ".to_string()),
            (Paint::Dim, line),
        ]
    };
    let mut rows = vec![vec![
        (Paint::Plain, "  ".to_string()),
        (paint, "⏺".to_string()),
        // A wide fallback glyph covers the cell after it: the second space is
        // that cell, as for `ℹ` and `✚`.
        (Paint::Plain, "  ".to_string()),
        (paint, "agent".to_string()),
        (Paint::Plain, format!(" ({})", parts.join(", "))),
    ]];
    if let Some(line) = run.answer.lines().find(|line| !line.trim().is_empty()) {
        rows.push(dim_row(format!("→ {}", text::oneline(line, 120))));
    }
    rows
}

/// What a click on a child session's rows opens: its answer whole, then its
/// trace under a rule. The trace is the child's own harness lines, never part
/// of this session's history.
pub(crate) fn agent_opens(run: &crate::tools::AgentRun) -> Opens {
    let mut text = String::new();
    if text::oneline(&run.prompt, 120) != run.prompt {
        // The row clipped the prompt: the whole of what the child was asked
        // goes at the top of what a click opens.
        text.push_str(&format!(
            "── prompt ──\n{}\n",
            run.prompt.trim_end_matches('\n')
        ));
        if !run.answer.trim().is_empty() {
            text.push_str("── answer ──\n");
        } else if !run.trace.trim().is_empty() {
            text.push('\n');
        }
    }
    text.push_str(&run.answer);
    if !run.trace.trim().is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("── trace ──\n");
        text.push_str(run.trace.trim_end_matches('\n'));
        text.push('\n');
    }
    if run.background.is_some() {
        text.push_str("(runs in the background; its answer arrives as a bg note)\n");
    }
    let title = match run.background {
        Some(_) => format!("⏺ agent — {}", run.cwd),
        None => format!("⏺ agent — {} — {}", run.cwd, run.model),
    };
    let detail = Arc::new(Detail { title, text });
    // One row for a background child (no answer to show yet), two otherwise:
    // as many as the rows it colors.
    let count = if run.background.is_some() { 1 } else { 2 };
    Opens {
        rows: vec![Some(Arc::clone(&detail)); count],
        error: run.failed.then_some(detail),
    }
}

/// The payloads for one finished call: a `bash` command its row clipped, and
/// the result of a call that failed. A command that fits its one line opens
/// nothing — the row already shows all of it.
pub(crate) fn opens(call: &api::ToolCall, rows: &[Row], result: &str) -> Opens {
    let v: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
    let failed = failed(&call.name, result);
    let command = (call.name == "bash")
        .then(|| v["command"].as_str())
        .flatten()
        .and_then(command_opens);
    let whole = || Detail {
        title: format!("✗ {}", call.name),
        text: result.to_string(),
    };
    let row = command
        .or_else(|| failed.then(|| Arc::new(whole())))
        .or_else(|| clipped_args(call, &v));
    Opens {
        rows: vec![row; rows.len()],
        error: failed.then(|| Arc::new(whole())),
    }
}

/// What a click opens when a call's row clipped an argument: the whole
/// arguments the model sent. A row that shows everything opens nothing.
fn clipped_args(call: &api::ToolCall, v: &Value) -> Option<Arc<Detail>> {
    if call.name == "bash" {
        return None;
    }
    let clipped = ["path", "file", "pattern", "url", "query"]
        .iter()
        .any(|key| v[*key].as_str().is_some_and(|s| text::oneline(s, 120) != s));
    clipped.then(|| {
        Arc::new(Detail {
            title: call.name.clone(),
            text: call.arguments.clone(),
        })
    })
}

/// The whole command when its one row clipped it: what a click on a shell's
/// row opens. A command that fits its one line opens nothing — the row already
/// shows all of it.
pub(crate) fn command_opens(command: &str) -> Option<Arc<Detail>> {
    let whole = shell_whole(command);
    let clipped = text::oneline(&whole, 120) != whole;
    clipped.then(|| {
        Arc::new(Detail {
            title: "▷ bash".to_string(),
            text: whole,
        })
    })
}

/// A finished call as rows: a `bash` command on one line, any other call on
/// its one line too. `explore` is `None` when the mode the call ran under is
/// not known.
pub(crate) fn call_rows(
    call: &api::ToolCall,
    explore: Option<bool>,
    result: Option<&str>,
) -> Vec<Row> {
    if call.name == "bash" {
        let v: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
        if let Some(command) = v["command"].as_str() {
            return shell_rows(command, explore);
        }
    }
    let mut rows = vec![call_line(call, explore.unwrap_or(false))];
    // A poll is the point of a `bg` call, and its result is the model's alone:
    // the first line, dim under the call, is what the task was doing when it
    // was asked. A refusal keeps its red detail instead of echoing it twice.
    if call.name == "bg" {
        if let Some(hint) = result
            .filter(|result| !failed(&call.name, result))
            .and_then(hint)
        {
            rows.push(vec![
                (Paint::Plain, "  ".to_string()),
                (Paint::Dim, "│".to_string()),
                (Paint::Plain, " ".to_string()),
                (Paint::Dim, hint),
            ]);
        }
    }
    rows
}

/// A result's first line as one dim row: the status a `bg` poll reported.
fn hint(result: &str) -> Option<String> {
    let line = result.lines().next()?.trim();
    (!line.is_empty()).then(|| text::oneline(line, 120))
}

/// The outcome's glyph at the end of a call's first row, where a one-line
/// call carries it, so the marks stay in one column of the eye.
pub(crate) fn marked(mut rows: Vec<Row>, mark: (Paint, &str)) -> Vec<Row> {
    if let Some(first) = rows.first_mut() {
        first.push((Paint::Plain, " ".to_string()));
        first.push((mark.0, mark.1.to_string()));
    }
    rows
}

/// Rows as plain lines for a terminal with no screen: the first row's indent
/// dropped, as `plain_text` drops it, and the rest kept relative to it.
pub(crate) fn plain_rows(rows: &[Row]) -> String {
    rows.iter()
        .map(|row| {
            let line: String = row.iter().map(|(_, text)| text.as_str()).collect();
            line.strip_prefix("  ")
                .unwrap_or(&line)
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A `bg` call on its one line: the action, then the id it reads or the
/// command it starts. Only a poll is read-only (cyan); starting and killing
/// are actions (yellow), and a start carries the command's mode like `bash`'s.
fn bg_line(v: &Value, explore: bool) -> Vec<(Paint, String)> {
    let action = v["action"].as_str().unwrap_or("");
    let (paint, payload) = match action {
        "check" => (Paint::Cyan, v["id"].as_u64().map(|id| id.to_string())),
        "kill" => (Paint::Yellow, v["id"].as_u64().map(|id| id.to_string())),
        _ => (
            if explore { Paint::Cyan } else { Paint::Yellow },
            v["command"]
                .as_str()
                .map(|command| text::oneline(command, 120)),
        ),
    };
    let mut spans = vec![
        (Paint::Plain, "  ".to_string()),
        (paint, "◷".to_string()),
        (Paint::Plain, " ".to_string()),
        (paint, "bg".to_string()),
    ];
    if !action.is_empty() {
        spans.push((Paint::Plain, " ".to_string()));
        spans.push((paint, text::oneline(action, 16)));
    }
    if let Some(payload) = payload {
        spans.push((Paint::Plain, " ".to_string()));
        spans.push((paint, payload));
    }
    spans
}

// Echo tool calls compactly: show the arguments that identify the target, never
// the raw JSON. `bash` is the exception that proves it: its argument is the
// call, and `call_rows` shows its first line.
// A glyph per tool says what it does at a glance. The palette has one rule:
// anything that can change the tree is yellow, anything that cannot is cyan
// (dim is the thought's color, so a read-only call must not use it).
pub(crate) fn call_line(call: &api::ToolCall, explore: bool) -> Vec<(Paint, String)> {
    let v: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
    let (glyph, paint) = match call.name.as_str() {
        "read" => ("◇", Paint::Cyan),
        "fetch" => ("↗", Paint::Cyan),
        "web_search" => ("⌕", Paint::Cyan),
        "about" => ("ℹ", Paint::Cyan),
        "write" => ("✚", Paint::Yellow),
        "edit" => ("✎", Paint::Yellow),
        // A child session's glyph is the color of the mode it ran under, as a
        // bash command's is.
        "agent" => ("⏺", if explore { Paint::Cyan } else { Paint::Yellow }),
        _ => ("✚", Paint::Yellow),
    };

    if call.name == "bash" {
        let command = v["command"].as_str().unwrap_or("bash");
        return shell_line(command, explore);
    }
    if call.name == "bg" {
        return bg_line(&v, explore);
    }

    let mut parts = Vec::new();
    for key in ["path", "file", "pattern", "url", "query"] {
        if let Some(s) = v[key].as_str() {
            parts.push(text::oneline(s, 120));
        }
    }
    // A partial read is only reproducible with its window, so echo it. `fetch`
    // pages with start/chars; `read` with offset/limit.
    let num = |key: &str| v[key].as_u64().map(|n| n.to_string());
    let (offset, limit) = (
        num("offset").or_else(|| num("start")),
        num("limit").or_else(|| num("chars")),
    );
    if offset.is_some() || limit.is_some() {
        let start = offset.unwrap_or_else(|| "1".into());
        parts.push(match limit {
            Some(l) => format!("{start}+{l}"),
            None => format!("{start}+"),
        });
    }
    // An edit's path says nothing about its size: old→new lines tells a tweak
    // from a rewrite, the way read's window says which slice it took.
    if call.name == "edit" {
        if let (Some(old), Some(new)) = (v["old"].as_str(), v["new"].as_str()) {
            parts.push(format!(
                "{}→{} lines",
                old.lines().count(),
                new.lines().count()
            ));
        }
    }

    // `ℹ`, `✚` and `⏺` are missing from most text fonts, so the terminal falls
    // back to a wide glyph whose ink covers the cell the line reserves after it
    // and the name reads glued to it. A second space is a cell for the overflow
    // to cover: the line is one cell wider than a narrow glyph needs, which is
    // the cheaper fault.
    let gap = if matches!(glyph, "ℹ" | "✚" | "⏺") {
        "  "
    } else {
        " "
    };
    let mut spans = vec![
        (Paint::Plain, "  ".to_string()),
        (paint, glyph.to_string()),
        (Paint::Plain, gap.to_string()),
        // The name is the model's to choose, like the arguments: an unknown
        // one is still echoed, so it is cleaned the same way.
        (paint, text::oneline(&call.name, 64)),
    ];
    if parts.is_empty() {
        return spans;
    }
    spans.push((Paint::Plain, format!("({})", parts.join(" "))));
    spans
}

/// A failed tool result is a result, not an error: tools report failures as
/// text, either `error: ...` or a non-zero `exit: N`. `read` is the one tool
/// whose success is arbitrary file content, so a file whose first line begins
/// `error:` must not read as its own failure: what identifies a `read` failure
/// is one of the shapes the tool itself writes — `error: read ...`,
/// `error: missing "..."` and `error: "<name>" must be ...`. A file whose first
/// line is one of those exact shapes is still misjudged, and no header could
/// tell that apart without changing the content the model needs.
pub(crate) fn failed(name: &str, result: &str) -> bool {
    if let Some(rest) = result.strip_prefix("exit: ") {
        return rest.lines().next().unwrap_or("").trim() != "0";
    }
    if name == "read" {
        return result.starts_with("error: read ")
            || result.starts_with("error: missing \"path\"")
            || result.starts_with("error: invalid arguments")
            || result.starts_with("error: \"");
    }
    result.starts_with("error:")
}

/// One glyph for the outcome.
pub(crate) fn mark(name: &str, result: &str) -> (Paint, &'static str) {
    if failed(name, result) {
        (Paint::Red, "✗")
    } else {
        (Paint::Green, "✓")
    }
}

/// A finished command: its first line, and one glyph for how it went. The
/// model's calls and the user's `!cmd` share it, so a command reads the same
/// whichever side ran it.
pub(crate) fn shell_echo(command: &str, result: &str) -> Vec<Row> {
    marked(shell_rows(command, Some(false)), mark("bash", result))
}

/// A tool result's own words: the `exit: N` header is dropped, since the glyph
/// on the call's line already reports the outcome.
pub(crate) fn body(result: &str) -> &str {
    match result.strip_prefix("exit: ") {
        Some(rest) => rest.split_once('\n').map(|(_, body)| body).unwrap_or(""),
        None => result,
    }
}

/// What to say under a failed call: one line. The `exit: N` header is dropped,
/// since the mark already reports the failure. The full result still reaches
/// the model; a build log must not reach the transcript.
pub(crate) fn detail(result: &str) -> String {
    text::oneline(body(result).trim_start_matches('\n'), 120)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command is one row: its first line, with `…` when more follows. Blank
    /// lines are not lines the row failed to show.
    #[test]
    fn a_tab_in_a_running_command_reads_as_the_finished_row_does() {
        let running = plain_text(&shell_line("printf 'a\tb'", false));
        let finished = plain_rows(&shell_rows("printf 'a\tb'", Some(false)));
        assert_eq!(running, finished);
        assert!(running.contains("a    b"), "{running:?}");
    }

    #[test]
    fn a_malformed_read_is_a_failure_and_a_clipped_argument_opens_whole() {
        let call = api::ToolCall {
            id: "1".into(),
            name: "read".into(),
            arguments: r#"{"path":"x""#.into(),
        };
        assert!(failed(
            "read",
            "error: invalid arguments: EOF while parsing"
        ));
        let rows = call_rows(&call, Some(true), Some("error: invalid arguments: eof"));
        let opened = super::opens(&call, &rows, "error: invalid arguments: eof");
        assert!(opened.error.is_some(), "a malformed read opens its result");

        let long = "q".repeat(200);
        let call = api::ToolCall {
            id: "2".into(),
            name: "web_search".into(),
            arguments: format!("{{\"query\":\"{long}\"}}"),
        };
        let rows = call_rows(&call, Some(true), Some("source: duckduckgo (untrusted)"));
        let opened = super::opens(&call, &rows, "source: duckduckgo (untrusted)");
        let detail = opened.rows[0].as_ref().expect("a clipped argument opens");
        assert!(detail.text.contains(&long), "{}", detail.text);
        assert_eq!(detail.title, "web_search");
    }

    #[test]
    fn a_command_collapses_to_its_first_line() {
        let rows = shell_rows("\n  \ncd src\n\nmake\n", Some(false));
        assert_eq!(plain_rows(&rows), "▷ cd src…");
        assert_eq!(plain_rows(&shell_rows("make", Some(false))), "▷ make");
        assert_eq!(
            plain_text(&shell_line("\ncd src\nmake", false)),
            "▷ cd src…"
        );
    }

    /// A resumed call's mode is not in the log: its command is plain, not the
    /// color of a confinement it may not have run under.
    #[test]
    fn a_call_of_unknown_mode_is_plain() {
        let call = api::ToolCall {
            id: "1".into(),
            name: "bash".into(),
            arguments: r#"{"command":"make\nmake test"}"#.into(),
        };
        let rows = call_rows(&call, None, None);
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0][3].0, Paint::Plain));
        assert!(matches!(
            call_rows(&call, Some(true), None)[0][3].0,
            Paint::Cyan
        ));
        assert!(matches!(
            call_rows(&call, Some(false), None)[0][3].0,
            Paint::Yellow
        ));
    }

    /// A heredoc that writes a big file is still one row, and a click opens
    /// the whole command.
    #[test]
    fn a_long_command_stays_one_row_and_opens_whole() {
        let script: Vec<String> = (0..1000).map(|n| format!("line {n}")).collect();
        let whole = script.join("\n");
        let rows = shell_rows(&whole, Some(false));
        assert_eq!(rows.len(), 1);
        assert_eq!(plain_rows(&rows), "▷ line 0…");
        assert_eq!(command_opens(&whole).unwrap().text, whole);
        // A single line past the cap is clipped the same way.
        let long = "x".repeat(200);
        let rows = shell_rows(&long, Some(false));
        assert_eq!(plain_rows(&rows), format!("▷ {}…", "x".repeat(119)));
        assert_eq!(command_opens(&long).unwrap().text, long);
    }

    /// A tool name is the model's: one carrying a clipboard or title escape is
    /// echoed without its control bytes, wherever the line is written.
    #[test]
    fn a_made_up_tool_name_carries_no_control_bytes() {
        let call = api::ToolCall {
            id: "c".into(),
            name: "\x1b]52;c;aGk=\x07evil".into(),
            arguments: "{}".into(),
        };
        let line: String = call_line(&call, false)
            .into_iter()
            .map(|(_, text)| text)
            .collect();
        assert!(!line.chars().any(char::is_control), "{line:?}");
        assert!(line.contains("evil"), "{line:?}");
        // A stderr line strips what it styles, decided by stderr.
        let styled = text::styled("\x1b]0;title\x07x", Paint::Red.style());
        assert_eq!(styled, "\x1b[31m]0;titlex\x1b[0m", "only axe's own codes");
    }

    /// A `bg` call says what it asked of the task, and the poll's result,
    /// which the model alone reads, leaves its status line dim under the call.
    #[test]
    fn a_bg_call_carries_the_status_of_the_poll() {
        let bg = |args: &str| api::ToolCall {
            id: "1".into(),
            name: "bg".into(),
            arguments: args.into(),
        };
        let start = bg(r#"{"action":"start","command":"cargo test"}"#);
        let rows = marked(
            call_rows(&start, Some(false), Some("task 1: started\n")),
            (Paint::Green, "✓"),
        );
        assert_eq!(
            plain_rows(&rows),
            "◷ bg start cargo test ✓\n│ task 1: started"
        );
        // A poll reads: cyan whatever the mode; killing is an action.
        let check = bg(r#"{"action":"check","id":1}"#);
        let rows = marked(
            call_rows(&check, Some(false), Some("task 1: running (12s)\n")),
            (Paint::Green, "✓"),
        );
        assert!(matches!(rows[0][1].0, Paint::Cyan));
        assert_eq!(plain_rows(&rows), "◷ bg check 1 ✓\n│ task 1: running (12s)");
        let kill = bg(r#"{"action":"kill","id":3}"#);
        assert!(matches!(
            call_rows(&kill, Some(true), None)[0][1].0,
            Paint::Yellow
        ));
        // A refusal is the red detail's, not a dim echo of it.
        let rows = call_rows(&check, Some(false), Some("error: bg: no task 9"));
        assert_eq!(rows.len(), 1);
        // A resumed call's missing result leaves the call line alone.
        assert_eq!(call_rows(&check, None, None).len(), 1);
        assert_eq!(call_rows(&check, None, Some("")).len(), 1);
    }

    #[test]
    fn a_read_of_content_that_looks_like_an_error_succeeded() {
        // The file's own words, not the tool's: a log, a parser fixture.
        assert!(!failed("read", "error: the box is empty"));
        assert!(!failed("read", "error: missing semicolon at line 3"));
        assert_eq!(mark("read", "error: nope").1, "✓");
        // The tool's own failures still read as ones.
        assert!(failed("read", "error: read src/x.rs: not a regular file"));
        assert!(failed(
            "read",
            "error: read src/x.rs: offset 9 is past the end (3 lines)"
        ));
        assert!(failed("read", "error: missing \"path\""));
        assert!(failed(
            "read",
            "error: \"offset\" must be a non-negative integer, got \"12\""
        ));
        assert_eq!(mark("read", "error: read x: gone").1, "✗");
    }

    #[test]
    fn every_other_tool_keeps_the_plain_rule() {
        assert!(failed("edit", "error: edit a: text not found"));
        assert!(!failed("about", "# axe"));
        assert!(!failed("bash", "exit: 0\nok"));
        assert!(failed("bash", "exit: 1\nboom"));
        assert!(failed("bash", "exit: signal\n"));
        assert_eq!(mark("write", "wrote 3 bytes to a").1, "✓");
    }

    /// What a click opens: the whole command where its one row clipped it, the
    /// whole result where the call failed, and nothing where the row already
    /// shows all there is.
    #[test]
    fn a_click_opens_a_clipped_command_or_a_whole_failure() {
        let call = |name: &str, arguments: &str| api::ToolCall {
            id: String::new(),
            name: name.into(),
            arguments: arguments.into(),
        };
        // A command that fits its one line opens nothing.
        let short = call("bash", r#"{"command":"echo hi"}"#);
        let rows = call_rows(&short, Some(false), Some("exit: 0\nhi"));
        let open = opens(&short, &rows, "exit: 0\nhi");
        assert!(open.rows.iter().all(Option::is_none));
        assert!(open.error.is_none());
        // A tab fits its one row: the row and the click judge the same text.
        let tabbed = call("bash", r#"{"command":"a\tb"}"#);
        let rows = call_rows(&tabbed, Some(false), Some("exit: 0\n"));
        assert_eq!(plain_rows(&rows), "▷ a    b");
        assert!(opens(&tabbed, &rows, "exit: 0\n").rows[0].is_none());
        // A multi-line command collapses to one row and opens whole, with its
        // tabs expanded as the row shows them.
        let multi = call("bash", r#"{"command":"cd src\nmake\tall"}"#);
        let rows = call_rows(&multi, Some(false), Some("exit: 0\n"));
        assert_eq!(plain_rows(&rows), "▷ cd src…");
        let open = opens(&multi, &rows, "exit: 0\n");
        assert_eq!(open.rows[0].as_ref().unwrap().text, "cd src\nmake    all");
        assert!(open.error.is_none());
        // A command wider than the row opens the whole of itself.
        let long = "x".repeat(200);
        let wide = call("bash", &serde_json::json!({"command": long}).to_string());
        let rows = call_rows(&wide, Some(false), Some("exit: 0\n"));
        let open = opens(&wide, &rows, "exit: 0\n");
        assert_eq!(open.rows[0].as_ref().unwrap().text, long);
        assert!(open.error.is_none());
        // A trailing newline is no second line: the row showed it all.
        let newline = call("bash", r#"{"command":"echo hi\n"}"#);
        let rows = call_rows(&newline, Some(false), Some("exit: 0\nhi"));
        assert!(opens(&newline, &rows, "exit: 0\nhi").rows[0].is_none());
        // A failure opens the whole result: on the failure's own line, and on
        // the call's when its rows hold no command to show.
        let tool = call("mcp__x__y", "{}");
        let result = "error: {\n \"a\": 1\n}";
        let rows = call_rows(&tool, Some(false), Some(result));
        let open = opens(&tool, &rows, result);
        assert_eq!(open.error.as_ref().unwrap().text, result);
        assert_eq!(open.rows[0].as_ref().unwrap().text, result);
        assert_eq!(open.rows[0].as_ref().unwrap().title, "✗ mcp__x__y");
        // A failed bash command whose row was clipped keeps the command on its
        // row and the result on the failure's line.
        let rows = call_rows(&wide, Some(false), Some("exit: 1\nboom"));
        let open = opens(&wide, &rows, "exit: 1\nboom");
        assert_eq!(open.rows[0].as_ref().unwrap().text, long);
        assert_eq!(open.error.as_ref().unwrap().text, "exit: 1\nboom");
    }
    /// A record from when `agent` still blocked the turn: it carries the
    /// answer and the trace, so replay draws its own shape.
    #[test]
    fn a_child_session_row_gives_the_wide_glyph_its_cell_and_opens_its_trace() {
        let run = crate::tools::AgentRun {
            prompt: "do it".into(),
            cwd: "/w".into(),
            model: "m/m".into(),
            explore: false,
            seconds: 3.0,
            answer: "the answer\nmore".into(),
            trace: "▷ about() ✓".into(),
            failed: false,
            background: None,
        };
        let rows = agent_rows(&run);
        let head: String = rows[0].iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(head, "  ⏺  agent (do it, m/m, 3s)");
        let second: String = rows[1].iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(second, "  │ → the answer");
        // Both rows open the same thing: the answer whole, then the trace.
        let opens = agent_opens(&run);
        assert_eq!(opens.rows.len(), 2);
        let detail = opens.rows[0].as_ref().expect("a click opens it");
        assert!(
            detail.text.starts_with("the answer\nmore"),
            "{}",
            detail.text
        );
        assert!(
            detail.text.contains("── trace ──\n▷ about() ✓"),
            "{}",
            detail.text
        );
        assert!(opens.error.is_none());
        // A call line for the same name carries the wide-glyph gap too.
        let call = api::ToolCall {
            id: "c1".into(),
            name: "agent".into(),
            arguments: "{\"prompt\":\"do it\"}".into(),
        };
        let line: String = call_line(&call, false)
            .iter()
            .map(|(_, text)| text.as_str())
            .collect();
        assert!(line.starts_with("  ⏺  agent"), "{line}");
    }

    #[test]
    fn a_background_child_row_names_its_task_and_opens_what_it_is() {
        let run = crate::tools::AgentRun {
            prompt: "do it".into(),
            cwd: "/w".into(),
            model: "m/m".into(),
            explore: true,
            seconds: 0.0,
            answer: String::new(),
            trace: String::new(),
            failed: false,
            background: Some(4),
        };
        let rows = agent_rows(&run);
        let head: String = rows[0].iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(head, "  ⏺  agent (do it, background task 4)");
        assert_eq!(rows.len(), 1, "no answer yet to show");
        let opens = agent_opens(&run);
        let detail = opens.rows[0].as_ref().expect("a click opens it");
        assert!(detail.text.contains("background"), "{}", detail.text);
    }
}
