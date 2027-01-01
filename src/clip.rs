//! The clipboard and the host's selection. A drag made in the transcript or
//! the prompt box is axe's own: the screen reads the cells the drag crossed
//! and puts them on the clipboard — the terminal itself by OSC 52, and the
//! first tool that takes them for the terminals that do not answer one. What axe did not select — a selection the
//! terminal or the multiplexer in front of it owns — it cannot see, so `Alt+Q`
//! asks the tools the machine carries and takes the newest answer, as a
//! blockquote the user answers under.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::ui;

/// A selection is quoted on one line, so a runaway answer (a whole file copied
/// by mistake) is cut before it reaches the prompt.
const MAX: usize = 4000;

/// The most a copy carries to the terminal: past this an OSC 52 is more than
/// a terminal takes, and more than the pty should be asked to swallow in one
/// write on the screen's thread. The tools still get the whole selection.
const CARRY: usize = 100 * 1024;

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

/// Put a selection on the clipboard, through the first tool that takes it. The
/// write and the wait for the tool to answer run on a thread of their own: a
/// tool that stalls must never hold up the screen. Nothing reports back — the
/// terminal's OSC 52, which every copy also sends, has no answer to wait for,
/// so a tool's failure says nothing about whether the selection landed.
pub(crate) fn copy(text: &str) {
    let text = text.to_string();
    std::thread::spawn(move || {
        for (program, args) in sinks() {
            if send(&text, program, args) {
                break;
            }
        }
    });
}

/// The selection as OSC 52 escapes: the clipboard the terminal sets itself,
/// no tool in between. Inside tmux it goes out twice: plain, for tmux's own
/// `set-clipboard` to answer, and in a DCS passthrough, for the terminals
/// tmux would not forward it to — tmux forwards only when the outer
/// terminal's terminfo carries `Ms`, which the common entries do not. A
/// terminal that answers both sets the same clipboard twice.
pub(crate) fn osc52(text: &str, tmux: bool) -> String {
    let osc = format!("\x1b]52;c;{}\x07", base64(cap(text, CARRY).as_bytes()));
    if tmux {
        format!("{osc}{}", crate::text::passthrough(&osc))
    } else {
        osc
    }
}

/// Base64, standard alphabet with padding: the payload OSC 52 carries.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = u32::from(chunk[0]) << 16
            | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
            | u32::from(*chunk.get(2).unwrap_or(&0));
        // A short tail takes two or three chars, the rest is padding.
        let take = chunk.len() + 1;
        for i in 0..4 {
            out.push(if i < take {
                ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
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
    // A host selection can carry control bytes; a quote is one line of text
    // on the prompt, never a sequence the terminal reads.
    let quoted: String = quoted.chars().filter(|c| !c.is_control()).collect();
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

/// How long one source has to answer, and the whole walk: a stalled clipboard
/// tool (a stopped multiplexer, a selection owner that never replies) must
/// never hold up the screen the press came from.
const ASK_WAIT: Duration = Duration::from_millis(400);
const ASK_TOTAL: Duration = Duration::from_millis(800);

/// The selection as the host reports it, trimmed and capped. `None` when no
/// tool answers — no multiplexer, no clipboard, or nothing selected.
pub(crate) fn selection() -> Option<String> {
    ask(&sources())
}

/// Walk the candidates until one answers with text. A tool that is not
/// installed, that fails, or that reports an empty selection is the next one's
/// turn: a terminal with nothing to hand over must not keep an old copy alive.
fn ask(candidates: &[(&str, &[&str])]) -> Option<String> {
    let started = Instant::now();
    for (program, args) in candidates {
        let left = ASK_TOTAL.saturating_sub(started.elapsed());
        if left.is_zero() {
            break;
        }
        let Ok(mut child) = Command::new(program)
            .args(*args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            // Its own group: a tool that forks a helper is killed whole.
            .process_group(0)
            .spawn()
        else {
            continue;
        };
        // The pipe drains on its own thread: a tool that writes more than the
        // pipe holds must not block on its own output while this waits. The
        // bytes come back over a channel, so a descendant that escaped the
        // tool's process group and still holds the pipe open cannot keep the
        // screen thread waiting past the deadline.
        let pipe = child.stdout.take().map(|mut pipe| {
            let (tx, rx) = mpsc::channel();
            let reader = std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tx.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            (reader, rx)
        });
        let tool_start = Instant::now();
        let wait = left.min(ASK_WAIT);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if tool_start.elapsed() >= wait || started.elapsed() >= ASK_TOTAL => {
                    // SAFETY: a plain kill of the group just spawned for this
                    // child; a stale id cannot outlive the unreaped child.
                    unsafe {
                        libc::kill(-(child.id() as i32), libc::SIGKILL);
                    }
                    let _ = child.wait();
                    break None;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => {
                    let _ = child.kill();
                    break None;
                }
            }
        };
        let Some(status) = status else {
            continue;
        };
        if !status.success() {
            continue;
        }
        let bytes = match pipe {
            Some((reader, rx)) => {
                let mut bytes = Vec::new();
                loop {
                    let left = ASK_TOTAL.saturating_sub(started.elapsed());
                    if left.is_zero() {
                        break;
                    }
                    match rx.recv_timeout(left) {
                        Ok(chunk) => bytes.extend_from_slice(&chunk),
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            let _ = reader.join();
                            break;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                    }
                }
                bytes
            }
            None => Vec::new(),
        };
        let text = String::from_utf8_lossy(&bytes);
        let text = text.trim();
        if !text.is_empty() {
            return Some(cap(text, MAX));
        }
    }
    None
}

/// The first `max` characters, cut where no character straddles the cut.
fn cap(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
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
    /// A source that never answers is given up on, not waited for: the press
    /// runs on the screen's thread.
    #[test]
    fn a_stalled_source_is_bounded_and_a_quick_one_answers() {
        let quick = ask(&[("sh", &["-c", "printf quick"])]);
        assert_eq!(quick.as_deref(), Some("quick"));
        let started = Instant::now();
        let stalled = ask(&[("sh", &["-c", "sleep 5"])]);
        assert!(stalled.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the walk waited {:?}",
            started.elapsed()
        );
        // A descendant that outlives the tool and still holds stdout open must
        // not hold the answer past the bound: what it printed is kept.
        let started = Instant::now();
        let held = ask(&[("sh", &["-c", "sleep 2 & printf quick"])]);
        assert_eq!(held.as_deref(), Some("quick"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the pipe held the walk for {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_quoted_selection_carries_no_control_bytes() {
        let mut screen = ui::Screen::test_screen(40, 10);
        put(&mut screen, Some("a\u{1b}[31mred\u{7} word".into()));
        let line = screen.take();
        assert!(line.contains("red"), "{line:?}");
        assert!(
            !line.chars().any(|c| c.is_control() && c != '\n'),
            "{line:?}"
        );
    }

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
        let cut = cap(&long, MAX);
        assert_eq!(cut.chars().count(), MAX);
        assert!(cut.chars().all(|c| c == '→'));
    }

    /// A copy is an escape the terminal answers itself: OSC 52 with the
    /// selection base64-encoded, no tool in between.
    #[test]
    fn the_selection_goes_to_the_terminal_as_osc52() {
        assert_eq!(osc52("alpha", false), "\x1b]52;c;YWxwaGE=\x07");
        assert_eq!(osc52("", false), "\x1b]52;c;\x07");
        // Multi-byte text is encoded as its bytes, not its chars.
        assert_eq!(osc52("é", false), "\x1b]52;c;w6k=\x07");
        // Inside tmux: plain for tmux itself, and a passthrough for the outer
        // terminal, whose terminfo may not carry `Ms`.
        assert_eq!(
            osc52("a", true),
            "\x1b]52;c;YQ==\x07\x1bPtmux;\x1b\x1b]52;c;YQ==\x07\x1b\\"
        );
    }

    /// An oversized selection is cut at the carry cap, on a char boundary:
    /// the escape is all a terminal will take, and the tools get it whole.
    #[test]
    fn a_huge_copy_is_cut_for_the_terminal() {
        let big = "→".repeat(CARRY + 5);
        let out = osc52(&big, false);
        let payload = out
            .strip_prefix("\x1b]52;c;")
            .and_then(|rest| rest.strip_suffix('\x07'))
            .unwrap();
        // CARRY three-byte chars, base64'd: four chars per three bytes.
        assert_eq!(payload.chars().count(), CARRY * 4);
    }

    #[test]
    fn base64_pads_the_tail() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }
}
