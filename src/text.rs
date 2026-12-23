//! Text the harness handles itself: bytes that came from somewhere else.
//!
//! A fetched page, a command's stderr and the model's own prose all reach the
//! terminal through here. Three things are the harness's, not the content's:
//! control bytes (a page can carry an escape sequence), the output cap (a
//! command can print a gigabyte) and the style (a `Style` becomes SGR in one
//! place, so the palette is one table).
//!
//! It is also the one writer of stdout and stderr while no `Screen` owns the
//! terminal: the startup lines, a piped run, the warnings. `clippy.toml`
//! refuses `print!` and `io::stdout()` everywhere else, so a stray write while
//! the screen is up cannot be added by accident, and a debug build asserts the
//! screen is down when one of these runs.

use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use ratatui::style::{Color, Modifier, Style};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Drop control bytes, keeping the two that lay text out. Content is never
/// trusted to be text: a page that carries ESC would otherwise paint.
pub fn strip_control(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// Whether a character may be drawn: a control byte paints on the terminal,
/// and an invisible format mark (a bidi override, a tag character) reorders or
/// hides what it shows.
pub(crate) fn shows(c: char) -> bool {
    !c.is_control() && !is_invisible(c)
}

/// The characters that occupy no cell but can reorder or hide text. The web
/// sanitizer strips them from a page; a transcript row and a frame field must
/// not carry them either.
pub(crate) fn is_invisible(c: char) -> bool {
    matches!(
        c as u32,
        0x00AD
            | 0x061C
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x2069
            | 0xFE00..=0xFE0F
            | 0xFEFF
            | 0xE0000..=0xE007F
            | 0xE0100..=0xE01EF
    )
}

/// The clusters a terminal paints as one: a base with its combining marks and
/// variation selectors, an emoji modifier, a ZWJ sequence, or a pair of
/// regional indicators (a flag). Width is measured per cluster, as ratatui
/// writes a cell, so what axe wraps is what the terminal draws.
pub(crate) fn clusters(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((start, first)) = chars.next() {
        let mut end = start + first.len_utf8();
        let mut after_zwj = first == '\u{200d}';
        let mut regional = is_regional(first);
        let mut paired = false;
        while let Some(&(i, next)) = chars.peek() {
            let zero = next != '\n' && next.width().unwrap_or(1) == 0;
            let modifier = ('\u{1f3fb}'..='\u{1f3ff}').contains(&next);
            let zwj = next == '\u{200d}';
            let flag = regional && is_regional(next) && !paired;
            if after_zwj || zero || modifier || flag || zwj {
                chars.next();
                end = i + next.len_utf8();
                if zwj {
                    after_zwj = true;
                } else {
                    after_zwj = false;
                    if flag {
                        paired = true;
                    }
                    if !is_regional(next) {
                        regional = false;
                    }
                }
            } else {
                break;
            }
        }
        out.push(&text[start..end]);
    }
    out
}

fn is_regional(c: char) -> bool {
    ('\u{1f1e6}'..='\u{1f1ff}').contains(&c)
}

/// The cells `text` takes as a terminal paints it. A control byte takes one
/// cell (the screen draws a space for it, the prompt box does too); anything
/// else is its cluster's string width, so an emoji presentation sequence is
/// two cells though its parts sum to one.
pub(crate) fn width(text: &str) -> usize {
    clusters(text)
        .iter()
        .map(|cluster| match cluster.chars().next() {
            Some(first) if first.is_control() => 1,
            _ => cluster.width(),
        })
        .sum()
}

/// Text a transcript row or a frame field may carry: `shows` per character,
/// with no exception for the newline a row cannot use.
pub fn displayable(text: &str) -> String {
    text.chars().filter(|c| shows(*c)).collect()
}

/// Text for a terminal with no screen: the screen's rule, `shows`, with the
/// line breaks and tabs a terminal lays out itself. An invisible format mark
/// (a bidi override) would reorder what the terminal shows, as on the screen.
/// `strip_control` stays for text that is not bound for a terminal: a
/// zero-width joiner there is content.
pub fn terminal_safe(text: &str) -> String {
    text.chars()
        .filter(|&c| c == '\n' || c == '\t' || shows(c))
        .collect()
}

/// Text for the terminal: stripped when there is one to strip for. Redirected
/// output keeps its bytes, so a pipe is the same text the page held.
pub fn terminal_text(text: &str) -> String {
    if stdout_is_terminal() {
        terminal_safe(text)
    } else {
        text.to_string()
    }
}

/// The longest notification body: a desktop banner shows a line or two.
const NOTICE_CHARS: usize = 200;

/// The bytes that ask the terminal to notify. Title and body are made safe
/// for a field: no control byte to end the sequence early, no `;` to start a
/// field of their own. Inside tmux an OSC goes through as a DCS passthrough,
/// every ESC doubled, which tmux forwards only with `allow-passthrough`; BEL
/// needs none, because tmux rings the outer terminal itself.
pub fn notification(via: crate::config::Via, title: &str, body: &str, tmux: bool) -> String {
    use crate::config::Via;
    let field = |text: &str| -> String {
        displayable(text)
            .replace(';', ",")
            .chars()
            .take(NOTICE_CHARS)
            .collect()
    };
    let osc = match via {
        Via::Bell => return "\x07".to_string(),
        // ConEmu reads `9;<digit>` as a command of its own, so the body
        // leads with the title.
        Via::Osc9 => format!("\x1b]9;{}: {}\x07", field(title), field(body)),
        Via::Osc777 => format!("\x1b]777;notify;{};{}\x07", field(title), field(body)),
    };
    if tmux {
        passthrough(&osc)
    } else {
        osc
    }
}

/// An OSC inside tmux's DCS passthrough: every ESC doubled, the DCS closed
/// with ST. tmux forwards it only with `allow-passthrough`; one rule, one
/// owner, for the notification and for OSC 52 alike.
pub(crate) fn passthrough(osc: &str) -> String {
    format!("\x1bPtmux;{}\x1b\\", osc.replace('\x1b', "\x1b\x1b"))
}

/// Char-safe cut, marked at the end: a description or a stderr tail longer
/// than the cap must not split a character, and only the start is kept.
pub fn cut(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(12)).collect();
    out.push_str(" …[truncated]");
    out
}

/// A server's error body as one error line's worth: an HTML error page or a
/// megabyte of JSON is the server's, not something to scroll past.
pub fn short(text: &str) -> String {
    cut(text.trim(), 400)
}

/// Keep both ends of an oversized result: the error is at the end and the
/// command is at the start, and the model can tell what was cut.
pub fn truncate(text: String, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text;
    }
    let marker = "\n...[truncated]...\n";
    let room = max.saturating_sub(marker.chars().count());
    if room == 0 {
        return text.chars().take(max).collect();
    }
    let head_len = room * 2 / 3;
    let tail_len = room - head_len;
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(total - tail_len).collect();
    format!("{head}{marker}{tail}")
}

/// The suffix a count takes: `format!("{n} item{}", plural(n))`.
pub fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// Fit text into `width` cells, ending with an ellipsis when it did not fit.
/// The one cap for text the user controls — a model id, a path, a title — so a
/// narrow row loses its tail rather than a word's second half.
pub fn clip(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let text = displayable(text);
    if text.width() <= width {
        return text.to_string();
    }
    let limit = width.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0;
    for piece in clusters(&text) {
        let cells = crate::text::width(piece).max(1);
        if used + cells > limit {
            break;
        }
        out.push_str(piece);
        used += cells;
    }
    out.push('…');
    out
}

/// The first line of `text`, capped at `max` cells, marked when anything was
/// dropped: a command or a tool call is one transcript line, whatever its
/// argument held.
pub fn oneline(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or("");
    let cut = line.width() > max;
    let mut out = clip(line, max);
    if !cut && text.lines().count() > 1 {
        out.push('…');
    }
    out
}

/// Keep both ends of `text`, `head` chars from the front and `tail` from the
/// back, marked where it was cut: the error is at the end and the command at
/// the start.
pub fn head_tail(text: &str, head: usize, tail: usize) -> String {
    let count = text.chars().count();
    if count <= head + tail + 1 {
        return text.to_string();
    }
    let front: String = text.chars().take(head).collect();
    let back: String = text.chars().skip(count - tail).collect();
    format!("{front}…[cut]…{back}")
}

/// A styled span as an ANSI string, for the paths that have no screen. The
/// names are the terminal's (`Color::Cyan`), never an RGB value of ours, so the
/// user's theme decides what each one is. Redirected output is plain.
pub fn ansi(text: &str, style: Style) -> String {
    if stdout_is_terminal() {
        styled(text, style)
    } else {
        text.to_string()
    }
}

/// `ansi` for a stderr line: stdout redirected to a file says nothing about
/// whether stderr is the terminal, and a line meant for it must be stripped by
/// what it is written to.
pub fn ansi_err(text: &str, style: Style) -> String {
    if stderr_is_terminal() {
        styled(text, style)
    } else {
        text.to_string()
    }
}

/// The codes for a span, whether or not there is a terminal to read. `ansi`
/// decides by stdout; this is what it does once that is known, so the styling
/// itself can be checked without borrowing the process's own output.
pub fn styled(text: &str, style: Style) -> String {
    let text = terminal_safe(text);
    let codes = codes(style);
    if codes.is_empty() {
        text
    } else {
        let codes: Vec<String> = codes.iter().map(u8::to_string).collect();
        format!("\x1b[{}m{text}\x1b[0m", codes.join(";"))
    }
}

/// The SGR number of one of the terminal's own colors, and nothing for a color
/// this harness must not use: the palette is the terminal's, so an `Rgb` or
/// `Indexed` value here would be a bug, and an unnamed one lands on the default.
fn color_code(color: Color) -> Option<u8> {
    Some(match color {
        Color::Black => 30,
        Color::Red => 31,
        Color::Green => 32,
        Color::Yellow => 33,
        Color::Blue => 34,
        Color::Magenta => 35,
        Color::Cyan => 36,
        Color::Gray => 37,
        Color::DarkGray => 90,
        Color::LightRed => 91,
        Color::LightGreen => 92,
        Color::LightYellow => 93,
        Color::LightBlue => 94,
        Color::LightMagenta => 95,
        Color::LightCyan => 96,
        Color::White => 97,
        Color::Reset | Color::Indexed(_) | Color::Rgb(_, _, _) => return None,
    })
}

fn codes(style: Style) -> Vec<u8> {
    let mut codes = Vec::new();
    // Every named color, foreground and background: one table per color, so a
    // piece cannot be colored on the screen and plain in a pipe.
    if let Some(code) = style.fg.and_then(color_code) {
        codes.push(code);
    }
    if let Some(code) = style.bg.and_then(color_code) {
        codes.push(code + 10);
    }
    for (bit, code) in [
        (Modifier::BOLD, 1),
        (Modifier::DIM, 2),
        (Modifier::ITALIC, 3),
        (Modifier::UNDERLINED, 4),
        (Modifier::CROSSED_OUT, 9),
    ] {
        if style.add_modifier.contains(bit) {
            codes.push(code);
        }
    }
    codes
}

// ---- output without a screen ----

/// Set while a `Screen` owns the terminal: it is the only writer then.
static SCREEN: AtomicBool = AtomicBool::new(false);

/// `Screen::new` raises it and `Screen::close` lowers it.
pub fn screen_owns_terminal(owns: bool) {
    SCREEN.store(owns, Ordering::SeqCst);
}

/// Whether a screen is up, for a caller that must not write when none is.
pub fn screen_is_up() -> bool {
    SCREEN.load(Ordering::SeqCst)
}

/// A write while the screen is up would land between its rows: a rendering
/// bug, caught here in a debug build and by every harness journey.
fn no_screen() {
    debug_assert!(
        !SCREEN.load(Ordering::SeqCst),
        "stdout or stderr written while the screen owns the terminal"
    );
}

#[allow(clippy::disallowed_methods)] // the one place stdout is asked
fn stdout_is_terminal() -> bool {
    io::stdout().is_terminal()
}

#[allow(clippy::disallowed_methods)] // the one place stderr is asked
fn stderr_is_terminal() -> bool {
    io::stderr().is_terminal()
}

/// Write `text` to stdout as the caller made it — styled through `ansi`, or
/// the model's words through `terminal_text` — and flush.
#[allow(clippy::disallowed_methods)] // the one writer of stdout without a screen
pub fn out(text: &str) {
    no_screen();
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

/// `out` for stderr: the harness's own account, never the answer.
#[allow(clippy::disallowed_methods)] // the one writer of stderr without a screen
pub fn err(text: &str) {
    no_screen();
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(text.as_bytes());
    let _ = stderr.flush();
}

/// One `axe:` line on stderr. The text may come from anywhere — a path, a
/// provider's error — so it is made safe for a terminal first.
pub fn warn(text: &str) {
    err(&format!("axe: {}\n", terminal_safe(text)));
}

/// Why a test did not run its path: a pass for a path that never ran must say
/// so, and stderr is where the test runner shows it.
#[cfg(test)]
#[allow(clippy::disallowed_macros)] // a test's own report
pub(crate) fn skip(test: &str, why: &str) {
    eprintln!("skip {test}: {why}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_bytes_per_escape_and_inside_tmux() {
        use crate::config::Via;
        assert_eq!(notification(Via::Bell, "axe", "x", false), "\x07");
        assert_eq!(notification(Via::Bell, "axe", "x", true), "\x07");
        assert_eq!(
            notification(Via::Osc9, "axe", "fix: done", false),
            "\x1b]9;axe: fix: done\x07"
        );
        assert_eq!(
            notification(Via::Osc777, "axe", "fix: done", false),
            "\x1b]777;notify;axe;fix: done\x07"
        );
        assert_eq!(
            notification(Via::Osc777, "axe", "b", true),
            "\x1bPtmux;\x1b\x1b]777;notify;axe;b\x07\x1b\\"
        );
    }

    /// A title or an error is the model's or a server's text: it must not
    /// end the sequence, start a field, or run on for a screen.
    #[test]
    fn notification_fields_cannot_escape_the_sequence() {
        use crate::config::Via;
        let bytes = notification(Via::Osc777, "a;b", "x\x07\x1b]52;c;aGk=\x1b\\y", false);
        assert_eq!(bytes, "\x1b]777;notify;a,b;x]52,c,aGk=\\y\x07");
        let long = notification(Via::Osc9, "axe", &"z".repeat(500), false);
        assert_eq!(long.matches('z').count(), NOTICE_CHARS);
    }

    /// The one cap behind `bash`, `web_search` and MCP: both ends survive, the
    /// result never grows past `max`, and a cut can never split a character.
    #[test]
    fn truncate_keeps_both_ends_without_splitting_a_character() {
        let out = truncate("é".repeat(2_000), 100);
        assert_eq!(out.chars().count(), 100, "{out}");
        assert!(out.contains("...[truncated]..."), "{out}");
        assert!(out.starts_with("éé"), "{out}");
        assert!(out.ends_with("éé"), "{out}");
        // An exact fit is left alone; one character more is cut to the cap.
        assert_eq!(truncate("x".repeat(100), 100), "x".repeat(100));
        assert_eq!(truncate("x".repeat(101), 100).chars().count(), 100);
        // Smaller than its own marker: the head is all there is room for.
        assert_eq!(truncate("y".repeat(50), 10).chars().count(), 10);
    }

    /// ANSI output only exists for a terminal, so the codes are what a test can
    /// read.
    #[test]
    fn every_named_color_has_a_code() {
        // Magenta was missing when the table was a hand-picked subset, so the
        // thinking level was colored on the screen and plain in a pipe.
        for (color, want) in [
            (Color::Black, 30),
            (Color::Red, 31),
            (Color::Green, 32),
            (Color::Yellow, 33),
            (Color::Blue, 34),
            (Color::Magenta, 35),
            (Color::Cyan, 36),
            (Color::Gray, 37),
            (Color::DarkGray, 90),
            (Color::LightRed, 91),
            (Color::LightGreen, 92),
            (Color::LightYellow, 93),
            (Color::LightBlue, 94),
            (Color::LightMagenta, 95),
            (Color::LightCyan, 96),
            (Color::White, 97),
        ] {
            assert_eq!(codes(Style::new().fg(color)), vec![want], "{color:?}");
            assert_eq!(codes(Style::new().bg(color)), vec![want + 10], "{color:?}");
        }
        // A color the palette does not use draws as the default.
        assert!(codes(Style::new().fg(Color::Reset)).is_empty());
        assert!(codes(Style::new().fg(Color::Rgb(1, 2, 3))).is_empty());
        assert!(codes(Style::new().fg(Color::Indexed(4))).is_empty());
    }

    #[test]
    fn modifiers_join_the_color() {
        let style = Style::new()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
        assert_eq!(codes(style), vec![36, 1, 4]);
        assert!(codes(Style::new()).is_empty());
    }

    #[test]
    fn a_terminal_line_drops_what_reorders_or_hides_text() {
        let styled = styled("a\u{202e}b\u{200b}c\td\x1b[2Je", Style::new());
        assert_eq!(styled, "abc\td[2Je");
        assert_eq!(terminal_safe("x\ny"), "x\ny");
        // Model-bound text keeps its joiners: only the terminal path drops them.
        assert_eq!(strip_control("a\u{200d}b"), "a\u{200d}b");
    }
}
