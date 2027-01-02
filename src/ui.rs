//! The screen: a viewport axe owns, a transcript in it, and a live frame at the
//! bottom.
//!
//! The terminal is axe's while a session runs (`Viewport::Fullscreen`): the
//! transcript is no longer the terminal's scrollback, it is a list of rows this
//! module wraps, keeps and paints. That is what makes the mouse usable
//! everywhere — a drag selects what axe drew, the wheel scrolls rows axe owns,
//! a click opens a row in place — and it is why the terminal's own scrollback
//! is not this session's history.
//!
//! Two zones and one rule: the frame is as tall as what it shows
//! (`Frame::layout`), it sits at the bottom, and whatever rows are left above it
//! are the transcript's viewport. A block is appended to the transcript's own
//! end (`Screen::write_rows`); nothing is placed against a terminal cursor.

use std::cell::RefCell;
use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ratatui::backend::CrosstermBackend;
#[cfg(test)]
use ratatui::backend::TestBackend;
#[cfg(test)]
use ratatui::buffer::{Buffer as Cells, Cell};
use ratatui::crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, KeyCode, KeyEvent, KeyModifiers,
    KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::{cursor, execute, queue, terminal};
use ratatui::layout::{Alignment, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as Outline, Borders, Paragraph};
use ratatui::{Frame as TermFrame, Terminal, TerminalOptions, Viewport};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::editor::Buffer;
use crate::markdown;
use crate::render::{Detail, Paint};
use crate::text::clip;

/// Blank cells at each screen edge: nothing is written against the border.
const PAD: u16 = 1;

/// The line the box is drawn around: a line above the text and a line below it,
/// with a column of the same at each side.
const PROMPT_EDGE: u16 = 1;
/// Blank cells of the box at the left and right of its text, so the text does
/// not sit against the line.
const PROMPT_PAD: usize = 1;
/// The prompt's cyan, for the rows a list has marked and for what the session
/// is talking to.
const PROMPT_STYLE: Style = Paint::Cyan.style();
/// Marker for an already committed line in the transcript.
const MARK: &str = "█";
const DIM: Style = Paint::Dim.style();
/// Under the queued lines: the key that takes them back, and nothing else.
const RECALL_HINT: &str = "↑ to edit";
/// The pending row's spinner: braille cells, one step of the turn each.
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
/// How long one spinner glyph stays: the row turns at the idle loop's pace,
/// not at the paint's.
const SPIN_MS: u128 = 100;
/// The most candidates the frame lists at once. The list is a window: past
/// this, the edge row carries an arrow saying which way it goes.
const MAX_HINTS: usize = 15;
const ERROR_STYLE: Style = Paint::Red.style();
/// A caution, never a failure: a question waiting for an answer, a tool set
/// that cannot write, a window that is nearly full. Also explore mode's box,
/// which says the tool set is read-only.
const CAUTION: Style = Paint::Yellow.style();
/// The pending row: what the harness is doing, while it is doing it, on its own
/// row above the queued lines, in magenta — the level's hue, on a row of its
/// own.
const PENDING_STYLE: Style = Paint::Magenta.style();
/// Mouse reporting: press, release, drag and the wheel (`1000`, `1002`) in SGR
/// (`1006`), so a drag over the transcript is axe's to read and the wheel is
/// axe's to answer. Motion with no button down (`1003`) is not asked for: it
/// would send an event per cell the pointer crosses. There is no mode that
/// reports a drag and leaves the wheel to the terminal, which is why axe draws
/// the scrolling too.
const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
/// The same three, off, on the way out of the terminal.
const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1002l\x1b[?1000l";
/// Rows one wheel notch scrolls.
const WHEEL: usize = 3;
/// How soon the same cell pressed again is a double click, and a third press
/// the line it is on.
const DOUBLE: Duration = Duration::from_millis(400);
/// The column a tool block's text starts at: after `  ▷ `, `  │ ` and the
/// four spaces a failure's words carry.
const TOOL_HANG: usize = 4;
/// A terminal's tab stop.
const TAB: usize = 8;

// ---- the pieces a caller names ----

/// The cells between two pieces of the info row.
pub const SEP: &str = "  ·  ";

/// The info row as one plain line, for the paths that have no screen to color.
pub fn info_text(parts: &[(Info, String)]) -> String {
    let texts: Vec<&str> = parts.iter().map(|(_, text)| text.as_str()).collect();
    texts.join(SEP)
}

/// A piece of the info row. The caller says what a piece is, not how it looks:
/// every color below is one of the terminal's own ANSI names, so the theme the
/// user chose decides what it actually is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Info {
    /// The directory the session runs in: dim, the color of what is only there
    /// to be read. The screen lifts it to the row's left end, ahead of the
    /// session's name.
    Dir,
    /// `provider/model`: the same cyan as the prompt, because it is the same
    /// thing, what this session is talking to.
    Selection,
    /// The thinking level: a knob next to the selection, so it gets its own
    /// color rather than sharing one.
    Level,
    /// The window, and how full it is when the provider counted one: green,
    /// then yellow, then red.
    Fill(Option<u8>),
    /// How fast the last answer was written: a measurement, read only when
    /// wanted, so dim.
    Speed,
    /// The cache the last request hit and wrote: a measurement of the window it
    /// rides behind.
    Cache,
    /// A mode that takes tools away.
    Mode,
}

impl Info {
    fn style(self) -> Style {
        match self {
            Info::Dir => DIM,
            Info::Selection => PROMPT_STYLE,
            Info::Level => Paint::Magenta.style(),
            Info::Fill(None) => DIM,
            Info::Fill(Some(full)) => match full {
                ..70 => Paint::Green.style(),
                70..90 => CAUTION,
                _ => ERROR_STYLE,
            },
            Info::Speed => DIM,
            Info::Cache => DIM,
            Info::Mode => CAUTION,
        }
    }
}

/// Whether `block` needs a blank row above it: everything but two tool calls in
/// a row, which are one block. Both writers place it, so a transcript reads the
/// same whether it has a screen or a pipe.
pub fn separated(last: Option<Block>, block: Block) -> bool {
    !(block == Block::Tool && last == Some(block))
}

/// The kind of the last transcript block. Everything but two tool calls in a
/// row is separated from what came before it by one blank line.
#[derive(Clone, Copy, PartialEq)]
pub enum Block {
    /// The line the user committed.
    User,
    /// Reasoning.
    Thought,
    /// Model text, or a command's output.
    Text,
    /// A tool call and its outcome.
    Tool,
}

// ---- keys and actions ----

/// What a key asked the caller to do.
#[derive(Debug, PartialEq)]
pub enum Action {
    /// Nothing to submit.
    None,
    /// The line is complete; the caller takes it with `commit`.
    Submit,
    /// Shift+Tab: the caller swaps modes. Nothing is submitted.
    Explore,
    /// Alt+Q: the caller quotes the host's selection into the prompt.
    Quote,
    /// A session chooser is open and the selection moved.
    MenuStep(isize),
    /// Enter on an empty line with a chooser open.
    MenuAccept,
    /// Delete on a chooser: the caller removes the row it stands on.
    MenuDelete,
    /// Ctrl-C: the line is settled without being submitted. It is on the
    /// screen for the caller to write (`Screen::take_dropped`); nothing is
    /// echoed and no turn follows.
    Dropped,
    /// Up with lines waiting for the boundary: the caller takes them back into
    /// the prompt, and clears the queue.
    Recall,
    /// Esc with a chooser open.
    MenuCancel,
    /// End of input.
    Eof,
}

// ---- the live frame ----

/// A chooser above the prompt: startup's recent sessions, `/sessions`, and the
/// models `/model` picks from.
struct Menu {
    header: String,
    rows: Vec<String>,
    selected: usize,
    scroll: usize,
    /// Rows the last draw had room for. Zero means the chooser is open but not
    /// visible, so its keys must not act.
    visible: usize,
    /// Typing starts a new session instead of searching: startup's behaviour.
    collapse_on_type: bool,
}

/// The candidates under the prompt and the row the marker is on. The marker
/// moves without touching the line, so the list is captured once against the
/// line it was taken from: `typed` holds that line, and an edit ends it.
struct Selection {
    typed: String,
    matches: Vec<String>,
    at: usize,
}

impl Selection {
    /// The list belongs to the line it was taken from: an edit ends it.
    fn belongs(&self, line: &str) -> bool {
        self.typed == line
    }
}

/// The prompt lines typed in this directory, and where the prompt is in them.
#[derive(Default)]
struct Recall {
    history: Vec<String>,
    draft: String,
    /// The entry shown, counting back from the newest.
    at: Option<usize>,
    /// Reverse search while it is open: the query and its match.
    search: Option<(String, Option<usize>)>,
}

/// What the live frame is for. A chooser is a different frame, not a taller
/// one: the mode, never the content, decides the frame's shape.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameShape {
    /// The prompt, with the candidates for what is typed in the rows above it.
    Idle,
    /// A chooser: its header and entries take the rows the candidates would.
    Choosing,
}

/// Where the live frame's parts sit, in screen rows of the frame itself.
#[derive(Clone, Copy)]
struct Frame {
    /// Candidates, or a chooser's header and its entries. Blank when unused.
    list: Rect,
    /// The pending row: the spinner and what the harness is doing, above the
    /// queued lines and a blank row apart from them. Blank while nothing is
    /// pending; none at all on a terminal too short to spare it.
    pending: Rect,
    /// The lines waiting for the turn boundary: a blank row, a row each, and
    /// the row that says Up takes them back. None at all while nothing waits.
    queued: Rect,
    /// The prompt. It grows with what was typed: one row per line, as many as
    /// the terminal can show, and only what no longer fits scrolls inside it.
    prompt: Rect,
    /// The session's name on the left, what it points at on the right, or the
    /// one question that outranks both.
    status: Rect,
}

/// The rows the frame asks for above its own: the prompt's wrapped rows, the
/// queued lines with their hint, the candidates, and whether the harness has
/// something pending to say. Clamped by `Frame::layout`, which decides how many
/// of them the terminal can spare.
#[derive(Clone, Copy, Default)]
struct Shown {
    prompt: u16,
    /// How many lines are waiting, not the rows they ask for: the blank row
    /// above them and the hint row below are the layout's.
    queued: u16,
    hints: u16,
    /// Whether there is a status to show on the pending row.
    pending: bool,
}

impl Frame {
    /// The frame for a screen this tall, its top row at zero: the shape, with
    /// `at` putting it where the screen has it.
    fn layout(height: u16, mode: FrameShape, shown: Shown) -> Frame {
        Frame::fit(height, mode, shown)
    }

    /// The frame for `height` rows, taking all of them but the transcript's
    /// when it asks to. One row above the frame is the transcript's from three
    /// rows up; a shorter terminal has none to give.
    fn fit(height: u16, mode: FrameShape, shown: Shown) -> Frame {
        let height = height.max(1);
        let budget = if height >= 3 { height - 1 } else { height };
        // The box is as tall as the prompt wrapped to: a line break the user
        // typed is a row they asked to see. One row is always there, and the
        // box takes a row above it and a row below.
        let prompt_rows = shown.prompt.max(1).saturating_add(2 * PROMPT_EDGE);
        // A blank row, the box, a blank row, the status and its blank row.
        let base = prompt_rows.saturating_add(4);
        if budget >= base {
            // What the box and the frame's own rows leave goes to the pending
            // row first, then the queue, then the list; the row above either
            // is the same rule as the blank row above the prompt.
            let mut extra = budget - base;
            let mut lead = 0u16;
            let mut pending_rows = 0u16;
            let mut queued_rows = 0u16;
            // The queue first: a line waiting for the boundary is nowhere else
            // on screen, so the pending row gives way to it, not the reverse.
            if shown.queued > 0 && extra >= 1 {
                let wanted = shown.queued.saturating_add(2);
                if extra > 1 {
                    let rows = wanted.min(extra - 1);
                    if rows >= 3 {
                        lead = 1;
                        queued_rows = rows;
                        extra -= 1 + rows;
                    }
                }
            }
            // The pending row costs its one row, and the frame's blank first
            // row when the queue has not claimed it already.
            let pending_cost = 1 + u16::from(lead == 0);
            if shown.pending && extra >= pending_cost {
                lead = 1;
                pending_rows = 1;
                extra -= pending_cost;
            }
            let mut list_rows = 0u16;
            let (wanted, least) = match mode {
                FrameShape::Idle => (shown.hints.min(MAX_HINTS as u16), 1),
                // A header, then entries: a chooser needs two rows at least,
                // and a one-row list would draw nothing at all.
                FrameShape::Choosing => ((height / 3).clamp(2, 10), 2),
            };
            if wanted >= least && extra >= least + u16::from(lead == 0) {
                let rows = wanted.min(extra - u16::from(lead == 0));
                lead = 1;
                list_rows = rows;
            }
            let rows = lead + list_rows + pending_rows + queued_rows + base;
            let area = Rect::new(0, 0, 0, rows);
            let list = Rect {
                y: lead,
                height: list_rows,
                ..area
            };
            let pending = Rect {
                y: lead + list_rows,
                height: pending_rows,
                ..area
            };
            let queued = Rect {
                y: lead + list_rows + pending_rows,
                height: queued_rows,
                ..area
            };
            let status = Rect {
                y: rows.saturating_sub(2),
                height: 1,
                ..area
            };
            return Frame {
                list,
                pending,
                queued,
                prompt: Rect {
                    y: lead + list_rows + pending_rows + queued_rows + 1,
                    height: prompt_rows,
                    ..area
                },
                status,
            };
        }
        // Not enough for the full box and the frame's own rows. The status
        // gives way first, so the box keeps its rows; a terminal that cannot
        // even hold the box leaves the row above it to the transcript.
        let bare = Rect {
            y: 0,
            height: 0,
            ..Rect::new(0, 0, 0, 0)
        };
        if height >= prompt_rows + 2 {
            let rows = prompt_rows + 1;
            let area = Rect::new(0, 0, 0, rows);
            return Frame {
                list: bare,
                pending: bare,
                queued: bare,
                prompt: Rect {
                    y: 1,
                    height: prompt_rows,
                    ..area
                },
                status: Rect {
                    y: rows - 1,
                    height: 0,
                    ..area
                },
            };
        }
        // Still too tall for that: the prompt is cropped, as long as a text row
        // fits inside its borders, and the blank row between the box and the
        // status stays.
        if budget >= 7 {
            let prompt_height = prompt_rows.min(budget - 4).max(3);
            let rows = prompt_height + 4;
            let area = Rect::new(0, 0, 0, rows);
            let bare = Rect {
                y: 0,
                height: 0,
                ..area
            };
            return Frame {
                list: bare,
                pending: bare,
                queued: bare,
                prompt: Rect {
                    y: 1,
                    height: prompt_height,
                    ..area
                },
                status: Rect {
                    y: rows - 2,
                    height: 1,
                    ..area
                },
            };
        }
        // Too short even for the box: one plain row of prompt text.
        let rows = height.saturating_sub(1).max(1);
        let area = Rect::new(0, 0, 0, rows);
        Frame {
            list: Rect {
                y: 0,
                height: 0,
                ..area
            },
            pending: Rect {
                y: 0,
                height: 0,
                ..area
            },
            queued: Rect {
                y: 0,
                height: 0,
                ..area
            },
            prompt: Rect {
                y: rows - 1,
                height: 1,
                ..area
            },
            status: Rect {
                y: rows - 1,
                height: 0,
                ..area
            },
        }
    }

    /// The same parts, `top` rows down the screen.
    fn at(&self, top: u16) -> Frame {
        let shift = |part: Rect| Rect {
            y: part.y + top,
            ..part
        };
        Frame {
            list: shift(self.list),
            pending: shift(self.pending),
            queued: shift(self.queued),
            prompt: shift(self.prompt),
            status: shift(self.status),
        }
    }

    /// The rows the frame takes: the status row and the blank row under it.
    fn height(&self) -> u16 {
        self.status.y + self.status.height + 1
    }

    /// The row the cursor sits on inside the prompt, giving the text the bottom
    /// of its box.
    fn prompt_top(&self, rows: u16) -> u16 {
        self.prompt.bottom().saturating_sub(rows).max(self.prompt.y)
    }
}

// ---- the terminal ----

enum Term {
    Real {
        term: Terminal<CrosstermBackend<Held>>,
        paint: Held,
    },
    #[cfg(test)]
    Test(Terminal<TestBackend>),
}

impl Term {
    fn size(&self) -> io::Result<ratatui::layout::Size> {
        match self {
            Term::Real { term, .. } => term.size(),
            #[cfg(test)]
            Term::Test(term) => term.size(),
        }
    }

    fn draw<F: FnOnce(&mut TermFrame)>(&mut self, draw: F) -> io::Result<()> {
        match self {
            Term::Real { term, .. } => term.draw(draw).map(|_| ()),
            #[cfg(test)]
            Term::Test(term) => term.draw(draw).map(|_| ()),
        }
    }

    /// Open or close one paint: its bytes leave as one write when it closes
    /// (see `Held`), inside a synchronized update, so a terminal that knows the
    /// mode shows the frame whole or not at all and one that does not ignores
    /// the markers.
    fn sync(&mut self, begin: bool) {
        match self {
            Term::Real { term, paint } => {
                if begin {
                    paint.hold(true);
                    let _ = queue!(term.backend_mut(), terminal::BeginSynchronizedUpdate);
                } else {
                    let _ = queue!(term.backend_mut(), terminal::EndSynchronizedUpdate);
                    paint.hold(false);
                    let _ = Write::flush(term.backend_mut());
                }
            }
            #[cfg(test)]
            Term::Test(_) => {}
        }
    }

    /// The whole screen: the viewport is the terminal now.
    #[cfg(test)]
    fn area(&mut self) -> Rect {
        let size = self.size().unwrap();
        Rect::new(0, 0, size.width, size.height)
    }

    /// Where the last draw left the cursor.
    #[cfg(test)]
    fn cursor(&mut self) -> Position {
        match self {
            Term::Real { .. } => unreachable!(),
            #[cfg(test)]
            Term::Test(term) => term.get_cursor_position().unwrap_or_default(),
        }
    }

    /// A test terminal changes size, as a real one does under a resize.
    #[cfg(test)]
    fn resize(&mut self, area: ratatui::layout::Rect) {
        match self {
            Term::Real { .. } => unreachable!(),
            #[cfg(test)]
            Term::Test(term) => term.resize(area).unwrap(),
        }
    }

    /// Bytes the terminal has to see outside a paint: a notification.
    fn emit(&mut self, bytes: &str) {
        match self {
            Term::Real { term, paint } => {
                paint.hold(false);
                let out = term.backend_mut();
                let _ = out.write_all(bytes.as_bytes());
                let _ = Write::flush(out);
            }
            #[cfg(test)]
            Term::Test(_) => {}
        }
    }
}

// ---- the screen ----

/// Full-line candidates for a line and its cursor, from whoever owns the state
/// they come from.
type Completer = Box<dyn Fn(&str, usize) -> Vec<String>>;

pub struct Screen {
    term: Term,
    /// The line being typed, its cursor and the last killed text.
    ed: Buffer,
    /// The session's name, on the left of the row under the prompt.
    name: String,
    /// The pending row: what the turn is doing, or what an operation is
    /// waiting on. Empty when the harness is idle.
    status: String,
    /// A question the user must answer, on the row under the prompt with the
    /// info row cleared: the status is metadata and can be cut, this cannot.
    alert: Option<String>,
    /// The lines submitted mid-turn, waiting for the boundary: one row each,
    /// above the prompt, oldest first.
    queued: Vec<String>,
    /// Right half of the row under the prompt, permanent: what this session is
    /// pointed at. Set by the caller, which owns the model, the thinking level
    /// and the window, and colored here.
    info: Vec<(Info, String)>,
    /// Explore mode: the box around the prompt changes color, so the mode is
    /// visible at the line being typed and not only in the info row.
    explore: bool,
    /// The slash-command menu, supplied by the caller, which owns the session
    /// state the menu reads. `None` leaves a command line with no candidates.
    slash: Option<Completer>,
    /// The candidates the arrows stepped through, if any: what the marker was
    /// moved to is what Enter runs.
    selection: Option<Selection>,
    /// The lines typed here before, and where the prompt is in them.
    recall: Recall,
    /// Lines Ctrl-C settled that the session has not written down yet.
    dropped: Vec<String>,
    /// How a path token is completed, when the caller has a filesystem to
    /// complete it against. `None` leaves prose alone.
    complete: Option<fn(&str, usize) -> Vec<String>>,
    /// The last block written, for the blank line between blocks.
    last: Option<Block>,
    /// Markdown being collected. A block is laid out once it ends, not once per
    /// line: a table needs its whole header, a paragraph its last line.
    md: markdown::Stream,
    /// Reasoning, collected the same way. Its own stream: a thought's last
    /// paragraph must not run into the answer's first.
    thought: markdown::Stream,
    /// A chooser above the prompt, when one is open.
    menu: Option<Menu>,
    restored: bool,
    /// State changed since the last frame. The loops paint; the setters only
    /// mark, so a change made while nobody is drawing cannot be lost.
    dirty: bool,
    /// A notification's bytes, sent by the next repaint once the frame under it
    /// is drawn: the ping arrives with the answer on screen, not before.
    notice: Option<String>,
    /// The transcript, as the logical rows a block was written as.
    log: Vec<Item>,
    /// Those rows wrapped to the width they were last laid out at, and the
    /// detail of the row a click opened under the one it came from.
    rows: Vec<Row>,
    /// The width `rows` was wrapped at, in cells inside the margins.
    wrap: usize,
    /// How many items of `log` are in `rows` already.
    folded: usize,
    /// Rows scrolled back from the tail. Zero follows the newest row.
    view: usize,
    /// Rows appended since the viewport left the tail: the count the row above
    /// the prompt reports, and what Ctrl+End dismisses. Zero at the tail.
    unseen: usize,
    /// The items of `log` whose rows the fold that follows rebuilds rather
    /// than writes: a refold puts existing text back, which is not text that
    /// arrived while the viewport was held back.
    rebuilt: usize,
    /// The item of `log` whose detail is open in place, when one is.
    expanded: Option<usize>,
    /// The drag over the transcript: where the button went down and where the
    /// pointer is, as a row of `rows` and a text column.
    drag: Option<Drag>,
    /// The last press of the left button: when, where, and how many in a row
    /// — a second selects the word under it, a third its line.
    click: Option<Click>,
    /// The drag inside the prompt box: the line as it was when the drag began,
    /// and where the button went down and the pointer is, as boundaries between
    /// the line's chars. An edit rewraps the rows, so a line that changed takes
    /// the selection with it.
    pdrag: Option<(String, Boundary, Boundary)>,
    /// The text the last drag copied, for Alt+Q to quote without asking the
    /// host for a selection it does not have.
    copied: Option<String>,
    /// The pending row's spinner step, and when the screen was made: the step
    /// follows the clock, not the paint rate.
    spin: usize,
    spin_epoch: Instant,
    /// Whether the last frame drew the pending row: a row the layout dropped
    /// has no glyph to turn, and spinning it would paint for nothing.
    spin_shown: bool,
}

/// One row of the transcript as a block wrote it, before the width that wraps
/// it is known, and what a click on it opens.
struct Item {
    line: Line<'static>,
    opens: Option<Arc<Detail>>,
    /// Cells the wrapped rows hang by, so a call's overflow starts under its
    /// glyph.
    hang: usize,
}

/// One display row: a logical row wrapped to the width, or a row of the detail
/// an item opened in place.
struct Row {
    line: Line<'static>,
    /// The item of `log` this row belongs to: a click reads it.
    item: usize,
}

/// The last press of the left button, for the clicks that follow it on the
/// same cell.
#[derive(Clone, Copy)]
struct Click {
    at: Instant,
    column: u16,
    row: u16,
    /// How many presses of the cell this is in a row: a double click at two, a
    /// triple at three.
    count: u8,
    /// The transcript row and text column the press landed on, when it was the
    /// transcript's: a detail the first click opened moves the rows, and the
    /// word is the one under the pointer that clicked, not what slid under it.
    at_row: Option<(usize, usize)>,
}

/// A mouse drag over the transcript, as a row of `rows` and a text column.
#[derive(Clone, Copy)]
struct Drag {
    anchor: (usize, usize),
    head: (usize, usize),
}

impl Drag {
    /// The two ends in reading order: the earlier cell first.
    fn ends(&self) -> ((usize, usize), (usize, usize)) {
        if (self.anchor.0, self.anchor.1) <= (self.head.0, self.head.1) {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }
}

/// A boundary between the prompt line's chars: the char index it stands at,
/// and whether a cell covers a char there — a row's end covers none.
type Boundary = (usize, bool);

/// The prompt box as the next `draw` lays it out, for the mouse to find the
/// text rows in.
struct PromptField {
    /// The screen row the first visible wrapped row sits on.
    y: u16,
    /// The wrapped rows the box has scrolled past, from the bottom up around
    /// the cursor.
    first: usize,
    /// How many wrapped rows the box shows.
    shown: usize,
    /// The screen column a row's text starts at.
    x: u16,
    /// The cells a row's text holds.
    cells: usize,
}

/// A panic hook: what the standard library keeps as one.
type Hook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// The hook that was installed before the screen took the terminal; `close`
/// puts it back, so nothing later on writes escapes to a stdout that is the
/// shell's again.
static PREVIOUS_HOOK: Mutex<Option<Hook>> = Mutex::new(None);

/// Restore the terminal on a panic of the thread that owns it, and only that
/// thread: a background panic must not put the terminal back under a main
/// thread that is still drawing.
fn install_hook() {
    let previous = std::panic::take_hook();
    *PREVIOUS_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(previous);
    let owner = std::thread::current().id();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == owner {
            let _ = write_stdout(MOUSE_OFF.as_bytes());
            ratatui::restore();
        }
        let guard = PREVIOUS_HOOK.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hook) = guard.as_ref() {
            hook(info);
        }
    }));
}

fn restore_hook() {
    if let Some(hook) = PREVIOUS_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        std::panic::set_hook(hook);
    }
}

impl Screen {
    /// Take the terminal. Fails if there is no terminal to take, or if the
    /// terminal cannot be put into raw mode.
    pub fn new() -> io::Result<Screen> {
        // The hook restores the terminal if this panics: without it the shell
        // inherits the alternate screen and a mouse that reports.
        install_hook();
        terminal::enable_raw_mode()?;
        let (backend, paint) = backend();
        let mut term = match Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fullscreen,
            },
        ) {
            Ok(term) => term,
            Err(e) => {
                let _ = terminal::disable_raw_mode();
                return Err(e);
            }
        };
        // Only disambiguation is asked for. Ascertaining Shift+Enter would mean
        // reporting every key as an escape code, which takes shifted characters
        // away from the terminal and makes this side guess a keyboard layout; a
        // new line is typed as Alt+Enter or Ctrl+J instead. Bracketed paste
        // keeps a pasted block one buffer, and a terminal that knows neither
        // ignores both.
        let _ = execute!(
            term.backend_mut(),
            terminal::EnterAlternateScreen,
            EnableBracketedPaste,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
        );
        // The mouse is always axe's: the wheel scrolls this transcript, and the
        // terminal's own scrolling has nowhere to go on the alternate screen.
        let _ = term.backend_mut().write_all(MOUSE_ON.as_bytes());
        let _ = Write::flush(term.backend_mut());
        crate::text::screen_owns_terminal(true);
        Ok(Screen::bare(Term::Real { term, paint }))
    }

    /// A screen whose terminal is already taken: every field starts where a
    /// session starts, and the first draw is owed.
    fn bare(term: Term) -> Screen {
        Screen {
            term,
            ed: Buffer::default(),
            name: String::new(),
            status: String::new(),
            alert: None,
            queued: Vec::new(),
            info: Vec::new(),
            explore: false,
            slash: None,
            selection: None,
            recall: Recall::default(),
            dropped: Vec::new(),
            complete: None,
            last: None,
            md: markdown::Stream::new(),
            thought: markdown::Stream::new(),
            menu: None,
            restored: false,
            dirty: true,
            notice: None,
            log: Vec::new(),
            rows: Vec::new(),
            wrap: 0,
            folded: 0,
            view: 0,
            unseen: 0,
            rebuilt: 0,
            expanded: None,
            drag: None,
            click: None,
            pdrag: None,
            copied: None,
            spin: 0,
            spin_epoch: Instant::now(),
            spin_shown: false,
        }
    }

    /// A screen shaped like a real one: the whole terminal is its viewport.
    #[cfg(test)]
    pub(crate) fn test_screen(width: u16, height: u16) -> Screen {
        let term = Terminal::with_options(
            TestBackend::new(width, height),
            TerminalOptions {
                viewport: Viewport::Fullscreen,
            },
        )
        .unwrap();
        Screen::bare(Term::Test(term))
    }

    #[cfg(test)]
    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty
    }

    #[cfg(test)]
    pub(crate) fn test_buffer(&self) -> &Cells {
        match &self.term {
            Term::Test(term) => term.backend().buffer(),
            Term::Real { .. } => unreachable!(),
        }
    }

    /// Everything the transcript holds, wrapped to the current width, oldest
    /// first: blank rows at either end are not transcript.
    #[cfg(test)]
    pub(crate) fn transcript(&mut self) -> Vec<String> {
        let cols = self.cols();
        self.sync_rows(cols);
        let pad = " ".repeat(usize::from(self.margin()));
        let mut rows: Vec<String> = self
            .rows
            .iter()
            .map(|row| {
                format!("{pad}{}", line_text(&row.line))
                    .trim_end()
                    .to_string()
            })
            .collect();
        while rows.last().is_some_and(|row| row.is_empty()) {
            rows.pop();
        }
        rows.drain(..rows.iter().take_while(|row| row.is_empty()).count());
        rows
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    pub fn set_status(&mut self, text: &str) {
        self.status = text.to_string();
        self.dirty = true;
    }

    /// The session's name, on the left of the row under the prompt: the
    /// bottom-left corner is the name's alone.
    pub fn set_name(&mut self, name: &str) {
        self.name = name.to_string();
        self.dirty = true;
    }

    /// A question the user must answer. It owns the row under the prompt and
    /// the info row steps aside for as long as it is up.
    pub fn set_alert(&mut self, text: Option<&str>) {
        self.alert = text.map(str::to_string);
        self.dirty = true;
    }

    /// The lines waiting for the turn boundary: one row each, oldest first.
    pub fn set_queued(&mut self, lines: &[String]) {
        self.queued = lines.to_vec();
        self.dirty = true;
    }

    pub fn set_info(&mut self, parts: impl IntoIterator<Item = (Info, String)>) {
        self.info = parts.into_iter().collect();
        self.dirty = true;
    }

    pub fn set_explore(&mut self, explore: bool) {
        self.explore = explore;
        self.dirty = true;
    }

    /// Where Tab looks for slash-command candidates: the caller's menu, which
    /// reads the session's live state. The screen holds no command table.
    pub fn set_slash_completer(&mut self, complete: impl Fn(&str, usize) -> Vec<String> + 'static) {
        self.slash = Some(Box::new(complete));
        self.dirty = true;
    }

    /// Where Tab looks for paths: the working directory, through the caller.
    /// A plain function, so `ui` never touches the filesystem itself.
    pub fn set_completer(&mut self, complete: fn(&str, usize) -> Vec<String>) {
        self.complete = Some(complete);
    }

    /// The lines typed in this directory before, oldest first: Up and Down walk
    /// them, Ctrl+R searches them.
    pub fn set_history(&mut self, history: Vec<String>) {
        self.recall.history = history;
        self.recall.at = None;
        self.recall.search = None;
    }

    /// Open a chooser. Rows are plain text; the marker is drawn on the selected
    /// one.
    pub fn set_menu(&mut self, header: &str, rows: Vec<String>, collapse_on_type: bool) {
        self.dirty = true;
        if rows.is_empty() {
            self.menu = None;
            return;
        }
        self.menu = Some(Menu {
            header: header.to_string(),
            rows,
            selected: 0,
            scroll: 0,
            visible: 0,
            collapse_on_type,
        });
    }

    /// Close the chooser, optionally leaving its rows in the transcript. They
    /// are committed without the selection marker: the choice is over.
    pub fn clear_menu(&mut self, commit: bool) {
        self.dirty = true;
        let Some(menu) = self.menu.take() else { return };
        if commit && !menu.rows.is_empty() {
            let lines: Vec<Line<'static>> = menu
                .rows
                .into_iter()
                .map(|row| Line::styled(row, DIM))
                .collect();
            self.write(lines, Block::Text);
        }
    }

    /// Whether a chooser is open, drawn or not: a filter typed into it is
    /// taken as a query, never as a message.
    pub fn menu_open(&self) -> bool {
        self.menu.is_some()
    }

    pub fn menu_selected(&self) -> usize {
        self.menu.as_ref().map(|menu| menu.selected).unwrap_or(0)
    }

    /// Open a chooser on the row the session already uses. The window follows
    /// at the next draw, so an entry far down the list is visible.
    pub fn menu_select(&mut self, index: usize) {
        self.dirty = true;
        let Some(menu) = &mut self.menu else { return };
        menu.selected = index.min(menu.rows.len().saturating_sub(1));
    }

    pub fn menu_move(&mut self, delta: isize) {
        self.dirty = true;
        let Some(menu) = &mut self.menu else { return };
        let last = menu.rows.len().saturating_sub(1);
        menu.selected = menu.selected.saturating_add_signed(delta).min(last);
    }

    /// A chooser is active only when the last draw had room for it. An open
    /// menu on a short screen must not eat Enter or the arrows.
    fn menu_active(&self) -> bool {
        // A chooser on a terminal too short to draw its rows is still a
        // chooser: the keys that pick a row must go on working.
        self.menu.is_some()
    }

    /// Keep the selected row inside the visible window.
    fn menu_follow(&mut self, visible: usize) {
        let Some(menu) = &mut self.menu else { return };
        if visible == 0 {
            return;
        }
        if menu.selected < menu.scroll {
            menu.scroll = menu.selected;
        }
        if menu.selected >= menu.scroll + visible {
            menu.scroll = menu.selected + 1 - visible;
        }
        menu.scroll = menu.scroll.min(menu.rows.len().saturating_sub(visible));
    }

    pub fn is_empty(&self) -> bool {
        self.ed.buf.is_empty()
    }

    /// The completed line, leaving the buffer empty. Whatever the prompt was
    /// recalling ends here: the line is settled.
    pub fn take(&mut self) -> String {
        self.dirty = true;
        self.selection = None;
        self.recall.at = None;
        self.recall.search = None;
        self.recall.draft.clear();
        self.ed.take()
    }

    /// The lines Ctrl-C settled and no one has written down yet. The screen
    /// sees the key wherever the prompt is live — idle, mid-turn or behind a
    /// `!cmd` — and only the session can write the file, so the line waits
    /// here for the caller that owns one.
    pub fn take_dropped(&mut self) -> Vec<String> {
        std::mem::take(&mut self.dropped)
    }

    /// Scroll the transcript `delta` rows: positive is back into the history,
    /// negative toward the tail. Back at the tail, the count of what arrived
    /// since the viewport left it goes.
    fn scroll(&mut self, delta: isize) {
        // A viewport cannot scroll back past the first row: at the tail of a
        // transcript that fits, the wheel is no step at all, so rows that
        // arrive later are followed rather than held against.
        let viewport = self.viewport_rows();
        let tail = self.rows.len().saturating_sub(viewport);
        self.view = self.view.saturating_add_signed(delta).min(tail);
        if self.view == 0 {
            self.unseen = 0;
        }
        self.drag = None;
        self.dirty = true;
    }

    /// The rows the transcript's viewport has, as the next `draw` lays it out.
    fn viewport_rows(&mut self) -> usize {
        let Ok(size) = self.term.size() else { return 0 };
        let cols = self.cols();
        let (rows, _, _) = self.prompt_extent(cols);
        let height = size.height.max(1);
        let layout = Frame::layout(height, self.mode(), self.shown(rows));
        usize::from(height.saturating_sub(layout.height()))
    }

    /// The viewport follows the newest row again.
    fn follow_tail(&mut self) {
        self.view = 0;
        self.unseen = 0;
    }

    /// A page, less four rows of context: what one screen holds, or eight rows
    /// on a screen too short to say.
    fn scroll_page(&mut self, pages: isize) {
        let page = self
            .term
            .size()
            .map(|size| usize::from(size.height).saturating_sub(4).max(8))
            .unwrap_or(20);
        self.scroll(pages.saturating_mul(page as isize));
    }

    /// Fold one key into the buffer. Holds no interrupt semantics: ESC belongs
    /// to the caller, which knows whether a turn is in flight.
    pub fn apply_key(&mut self, key: KeyEvent) -> Action {
        self.dirty = true;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        // A reverse search owns the keys while it is open: they edit the query,
        // not the line.
        if self.recall.search.is_some() {
            if let Some(action) = self.search_key(key) {
                return action;
            }
            self.recall.search = None;
        }
        // A run of kills joins in one slot; any other key ends the run.
        let chain = std::mem::take(&mut self.ed.chain);
        match key.code {
            // A chooser owns the arrows and Esc while it is open. Enter on an
            // empty line accepts it; Enter on a search query submits as usual.
            KeyCode::Up if self.menu_active() => return Action::MenuStep(-1),
            KeyCode::Down if self.menu_active() => return Action::MenuStep(1),
            KeyCode::Esc if self.menu.is_some() => return Action::MenuCancel,
            KeyCode::Enter if self.menu_active() && self.ed.buf.is_empty() => {
                return Action::MenuAccept
            }
            // Delete belongs to the chooser only while no query is being
            // typed: a query's own Delete edits the line, never a row.
            KeyCode::Delete if self.menu_active() && self.ed.buf.is_empty() => {
                return Action::MenuDelete
            }
            // Esc closes a detail that a click opened, before it is anything
            // else: it belongs to the row, not to the turn.
            KeyCode::Esc if self.expanded.is_some() => {
                self.expanded = None;
                self.refold();
                return Action::None;
            }
            // The transcript scrolls under its own keys as well as the wheel: a
            // terminal without a mouse still reads the history.
            KeyCode::PageUp => {
                self.scroll_page(1);
                return Action::None;
            }
            KeyCode::PageDown => {
                self.scroll_page(-1);
                return Action::None;
            }
            KeyCode::Up if alt => {
                self.scroll(1);
                return Action::None;
            }
            KeyCode::Down if alt => {
                self.scroll(-1);
                return Action::None;
            }
            // Ctrl+End takes a scrolled-back viewport to the tail: what the row
            // above the prompt counts waits there for it.
            KeyCode::End if ctrl => {
                self.follow_tail();
                return Action::None;
            }
            // A new line, not a submission: Alt is the ESC-prefixed form every
            // terminal sends. Shift+Enter is deliberately not a binding.
            KeyCode::Enter if alt => self.insert_char('\n'),
            // Enter runs the marked command, whether the marker was stepped to
            // or is still on the first row of a list that just appeared. An `@`
            // list is a choice of path: Enter takes it and closes the list, and
            // sends nothing.
            KeyCode::Enter if self.take_path() => {}
            KeyCode::Enter => {
                self.take_marked();
                return Action::Submit;
            }
            KeyCode::Backspace if alt || ctrl => {
                self.ed.chain = chain;
                self.ed.kill_word_back();
            }
            KeyCode::Backspace => self.ed.backspace(),
            KeyCode::Delete => self.ed.delete(),
            KeyCode::Left if alt || ctrl => self.ed.word_back(),
            KeyCode::Right if alt || ctrl => self.ed.word_forward(),
            KeyCode::Left => self.ed.cursor = self.ed.cursor.saturating_sub(1),
            KeyCode::Right => self.ed.cursor = (self.ed.cursor + 1).min(self.ed.len()),
            KeyCode::Home => self.ed.cursor = 0,
            KeyCode::End => self.ed.cursor = self.ed.len(),
            KeyCode::Tab => self.complete(),
            // A queue on screen is what Up is worth: it is the line ahead, and
            // the hint under the stack says so. An empty queue leaves the
            // arrows on the history they always walked.
            KeyCode::Up if !self.queued.is_empty() => return Action::Recall,
            KeyCode::Up => self.arrow(true),
            KeyCode::Down => self.arrow(false),
            KeyCode::BackTab => return Action::Explore,
            // Alt+Q quotes a passage of the conversation: the caller asks the
            // host for the selection, and what it inserts is a pointer, not a
            // copy.
            KeyCode::Char('q') if alt => return Action::Quote,
            // A shell's Ctrl-C: drop what was typed, keep the prompt. The line
            // is a history step like a committed one, so it is handed back for
            // the caller to remember: the screen holds the walk, the state tree
            // holds the file, and both must learn of it. A repeat of the newest
            // is the one line neither takes twice, as `append_history_file`
            // reads it too.
            KeyCode::Char('c') if ctrl => {
                let line = self.take();
                // A step on the walk is a step on the file, by the same rule:
                // the screen holds it for the session that writes the file.
                if self.remember(&line) {
                    self.dropped.push(line);
                }
                return Action::Dropped;
            }
            KeyCode::Char('d') if ctrl && self.ed.buf.is_empty() => return Action::Eof,
            KeyCode::Char('d') if ctrl => self.ed.delete(),
            KeyCode::Char('a') if ctrl => self.ed.cursor = 0,
            KeyCode::Char('e') if ctrl => self.ed.cursor = self.ed.len(),
            KeyCode::Char('b') if ctrl => self.ed.cursor = self.ed.cursor.saturating_sub(1),
            KeyCode::Char('f') if ctrl => self.ed.cursor = (self.ed.cursor + 1).min(self.ed.len()),
            KeyCode::Char('b') if alt => self.ed.word_back(),
            KeyCode::Char('f') if alt => self.ed.word_forward(),
            KeyCode::Char('w') if ctrl || alt => {
                self.ed.chain = chain;
                self.ed.kill_word_back();
            }
            KeyCode::Char('d') if alt => {
                self.ed.chain = chain;
                self.ed.kill_word_forward();
            }
            KeyCode::Char('u') if ctrl => {
                self.ed.chain = chain;
                self.ed.kill_to_start();
            }
            KeyCode::Char('k') if ctrl => {
                self.ed.chain = chain;
                self.ed.kill_to_end();
            }
            KeyCode::Char('y') if ctrl => self.ed.yank(),
            KeyCode::Char('t') if ctrl => self.ed.transpose_chars(),
            KeyCode::Char('t') if alt => self.ed.transpose_words(),
            KeyCode::Char('r') if ctrl => self.start_search(),
            // Ctrl+J is the newline byte, and what a terminal-side Shift+Enter
            // mapping sends. One buffer character, not a submission.
            KeyCode::Char('j') if ctrl => self.insert_char('\n'),
            KeyCode::Char(c) if !ctrl && !alt => self.insert_char(c),
            _ => {}
        }
        Action::None
    }

    /// Commit the line: echo it into the transcript and return it.
    ///
    /// A line of nothing but spaces submits nothing (`parse_command` reads it
    /// as empty), so it leaves no block behind either.
    pub fn commit(&mut self) -> String {
        let line = self.take();
        if !line.trim().is_empty() {
            self.remember(&line);
            self.echo(&line);
        }
        self.status.clear();
        self.alert = None;
        line
    }

    /// Take the prompt for a chooser's filter, leaving no block and no history
    /// step: a query is not a message. The status and alert go with it.
    pub fn take_query(&mut self) -> String {
        let line = self.take();
        self.status.clear();
        self.alert = None;
        line
    }

    /// A user line from somewhere else: the resumed transcript, or one the turn
    /// took mid-way. It is complete already, so the same layout as a committed
    /// line, without a buffer.
    pub fn echo_user(&mut self, line: &str) {
        self.flush();
        self.echo(line);
    }

    fn echo(&mut self, line: &str) {
        // The user's own line, as it was typed: no markdown, so the transcript
        // is an exact record of what the model was handed. The trailing
        // newline was the Enter key, not a row of its own.
        let line = line.trim_end_matches('\n');
        let rows: Vec<Line<'static>> = line
            .split('\n')
            .map(|row| {
                Line::from(vec![
                    Span::styled(format!("{MARK} "), PROMPT_STYLE),
                    Span::styled(row.to_string(), PROMPT_STYLE),
                ])
            })
            .collect();
        self.write(rows, Block::User);
    }

    /// Append lines to the transcript. A line longer than the field is wrapped
    /// when the frame is laid out, not here: the width can change.
    #[cfg(test)]
    pub fn insert(&mut self, lines: Vec<Line<'static>>, block: Block) {
        self.insert_opens(lines, Vec::new(), block);
    }

    /// Append lines with what a click on each opens in place: the opens line up
    /// with the lines, one per line.
    pub fn insert_opens(
        &mut self,
        lines: Vec<Line<'static>>,
        opens: Vec<Option<Arc<Detail>>>,
        block: Block,
    ) {
        // Anything that is not model text ends the block being collected: a
        // paragraph must not straddle a tool call, a thought, or a turn.
        if block != Block::Text {
            self.flush();
        }
        let lines = lines
            .into_iter()
            .enumerate()
            .map(|(i, line)| (line, opens.get(i).cloned().flatten()))
            .collect();
        self.write_rows(lines, block);
    }

    /// End the collected markdown: what it rendered to joins the transcript.
    pub fn flush(&mut self) {
        // Reasoning may be the last thing a round wrote.
        self.end_thought();
        let mut lines = Vec::new();
        self.md.flush(self.cols(), &mut lines);
        if !lines.is_empty() {
            self.write(lines, Block::Text);
        }
    }

    /// The width inside the margins.
    fn cols(&self) -> usize {
        let width = self.term.size().map(|s| s.width).unwrap_or(80).max(1) as usize;
        let margin = PAD.min(width.saturating_sub(1) as u16) as usize;
        width.saturating_sub(2 * margin).max(1)
    }

    /// A chooser is not the prompt's frame but its own.
    fn mode(&self) -> FrameShape {
        if self.menu.is_some() {
            FrameShape::Choosing
        } else {
            FrameShape::Idle
        }
    }

    /// The prompt's shape in a field `cols` wide: how many rows it wraps to,
    /// and the cursor's row and column. The text keeps a cell of field on each
    /// side, so a row never runs into the block's edge.
    fn prompt_extent(&self, cols: usize) -> (usize, usize, usize) {
        prompt_extent(&self.ed.buf, self.ed.cursor, prompt_text_cols(cols))
    }

    /// The rows the frame has to show, with a prompt of `prompt` rows and
    /// `hints` candidates already computed: what the frame is as tall as.
    fn shown_with(&self, prompt: usize, hints: usize) -> Shown {
        Shown {
            prompt: u16::try_from(prompt).unwrap_or(u16::MAX),
            queued: u16::try_from(self.queued.len()).unwrap_or(u16::MAX),
            hints: u16::try_from(hints).unwrap_or(u16::MAX),
            pending: !self.status.is_empty(),
        }
    }

    /// `shown_with`, computing the candidates once.
    fn shown(&self, prompt: usize) -> Shown {
        let hints = if self.menu.is_some() {
            0
        } else {
            self.hints().0.len()
        };
        self.shown_with(prompt, hints)
    }

    /// How many rows the frame takes, as the next `draw` will lay it out.
    #[cfg(test)]
    fn frame_height(&mut self) -> u16 {
        let size = self.term.size().unwrap();
        let cols = self.cols();
        let (rows, _, _) = self.prompt_extent(cols);
        Frame::layout(size.height, self.mode(), self.shown(rows)).height()
    }

    /// The first row of the live frame: the transcript's viewport is above it.
    #[cfg(test)]
    fn frame_top(&mut self) -> u16 {
        let size = self.term.size().unwrap();
        let cols = self.cols();
        let (rows, _, _) = self.prompt_extent(cols);
        let layout = Frame::layout(size.height, self.mode(), self.shown(rows));
        size.height.saturating_sub(layout.height())
    }

    /// Where the frame is, as the next `draw` will put it. The tests read a
    /// part's rows from here, so what they inspect is what was drawn.
    #[cfg(test)]
    fn frame(&mut self) -> Frame {
        let size = self.term.size().unwrap();
        let cols = self.cols();
        let (rows, _, _) = self.prompt_extent(cols);
        let layout = Frame::layout(size.height, self.mode(), self.shown(rows));
        layout.at(size.height.saturating_sub(layout.height()))
    }

    /// Put a block into the transcript.
    fn write(&mut self, lines: Vec<Line<'static>>, block: Block) {
        let lines = lines.into_iter().map(|line| (line, None)).collect();
        self.write_rows(lines, block);
    }

    /// The same, with what a click on each line opens in place.
    fn write_rows(&mut self, lines: Vec<(Line<'static>, Option<Arc<Detail>>)>, block: Block) {
        self.dirty = true;
        // Whatever follows a thought ends it, and the thought goes first.
        if block != Block::Thought {
            self.end_thought();
        }
        let mut lines = lines;
        // The separator belongs to the writer: a caller's own trailing blank
        // rows would be a second one, and a block that is nothing but blanks is
        // not a block at all.
        while lines.last().is_some_and(|(line, _)| blank(line)) {
            lines.pop();
        }
        // A block never begins with a blank row either: the separator below
        // would be a second one.
        let lead = lines
            .iter()
            .position(|(line, _)| !blank(line))
            .unwrap_or(lines.len());
        lines.drain(..lead);
        if lines.is_empty() {
            return;
        }
        // A new block moves the transcript, so the selection goes.
        self.drop_selection();
        // Consecutive tool calls are one block: they belong together. A user
        // line is its own, and markdown arrives one laid-out block at a time,
        // so neither continues.
        let continues = !separated(self.last, block);
        if !continues {
            lines.insert(0, (Line::default(), None));
        }
        self.last = Some(block);
        // A call's text starts under its glyph: a row it wraps to starts there
        // too, so the overflow never reads as a line of its own.
        let hang = if block == Block::Tool { TOOL_HANG } else { 0 };
        for (line, opens) in lines {
            self.log.push(Item {
                line: expand_tabs(line),
                opens,
                hang,
            });
        }
    }

    /// Bring `rows` up to date: rewrap everything when the width changed, and
    /// fold in the items of `log` that are not there yet. A detail opened in
    /// place is folded under the row it came from.
    fn sync_rows(&mut self, cols: usize) {
        if self.wrap != cols && self.wrap != 0 {
            // The rows are laid out again, so what a drag stood for is gone:
            // its text was read at the old width.
            self.drop_selection();
        }
        if self.wrap != cols {
            self.wrap = cols;
            self.rows.clear();
            self.folded = 0;
            self.rebuilt = self.log.len();
        }
        let mut added = 0usize;
        while self.folded < self.log.len() {
            let index = self.folded;
            self.folded += 1;
            // What a refold rebuilds is the text that was already there; only
            // an item past `rebuilt` arrived while the viewport was held back.
            let fresh = index >= self.rebuilt;
            let before = self.rows.len();
            // The detail a click opened goes under the row it came from, and
            // the rows after it keep their own item.
            let detail = self.log[index].opens.clone();
            let item = &self.log[index];
            let rows = wrap(sanitised(item.line.clone()), cols, item.hang);
            for line in rows {
                self.rows.push(Row { line, item: index });
            }
            if let (Some(detail), Some(_)) = (detail, self.expanded.filter(|&at| at == index)) {
                for line in detail_rows(&detail, cols) {
                    self.rows.push(Row {
                        line: sanitised(line),
                        item: index,
                    });
                }
            }
            if fresh {
                added += self.rows.len() - before;
            }
        }
        self.rebuilt = 0;
        // A viewport scrolled back holds what it shows: the rows appended since
        // it left the tail push `view` out with them, so the rows stay where
        // they are on the screen, and `unseen` says how many arrived.
        if added > 0 && self.view > 0 {
            self.view += added;
            self.unseen += added;
        }
    }

    /// Rebuild the wrapped rows from scratch: a detail opened or closed, or a
    /// width that changed.
    fn refold(&mut self) {
        self.folded = 0;
        self.rows.clear();
        self.rebuilt = self.log.len();
    }

    /// Model text, a line at a time. The lines are markdown: they are collected
    /// until the block they belong to ends.
    pub fn text(&mut self, text: &str) {
        self.streamed(text, false);
    }

    /// Reasoning is model text with one difference: dimmed, and its own stream,
    /// so a thought's last paragraph cannot run into the answer's first.
    fn streamed(&mut self, text: &str, thought: bool) {
        let width = self.cols();
        for line in split(text) {
            let mut lines = Vec::new();
            if thought {
                self.thought.push(line, width, &mut lines);
                self.notes(lines);
            } else {
                self.md.push(line, width, &mut lines);
                // One write per rendered block: the block separator belongs
                // between them, not once per chunk.
                if !lines.is_empty() {
                    self.write(lines, Block::Text);
                }
            }
        }
    }

    /// What a start said before this screen was up: the logo and its notices,
    /// the providers as they answered, the first start's own answers. They are
    /// the transcript's first block, so the words written before the screen
    /// existed are no longer the alternate screen's to hide.
    pub fn splash(&mut self, lines: Vec<Line<'static>>) {
        self.write(lines, Block::Text);
    }

    /// Text this binary produced, not the model's: written as it is, one
    /// transcript line per line. Markdown belongs to the model and the user.
    pub fn output(&mut self, text: &str) {
        self.plain(text, Style::new(), "", Block::Text);
    }

    /// One transcript line per line of `text`, indented by `indent` and painted
    /// with `style`: the shape of everything the binary itself says.
    fn plain(&mut self, text: &str, style: Style, indent: &str, block: Block) {
        self.flush();
        let lines: Vec<Line<'static>> = split(text)
            .into_iter()
            .map(|line| Line::styled(format!("{indent}{line}"), style))
            .collect();
        if !lines.is_empty() {
            self.write(lines, block);
        }
    }

    /// Reasoning, dim: the model's notes, not its answer.
    pub fn thought(&mut self, text: &str) {
        self.streamed(text, true);
    }

    /// End the reasoning: its last line was unfinished while it streamed, so
    /// the paragraph it belongs to is finished only now.
    fn end_thought(&mut self) {
        let mut lines = Vec::new();
        self.thought.flush(self.cols(), &mut lines);
        self.notes(lines);
    }

    /// Laid-out reasoning: the renderer's styles stay, dim goes on top, so bold,
    /// code and links are still told apart inside a thought.
    fn notes(&mut self, mut lines: Vec<Line<'static>>) {
        if lines.is_empty() {
            return;
        }
        for line in &mut lines {
            for span in &mut line.spans {
                span.style = span.style.add_modifier(Modifier::DIM);
            }
        }
        self.write(lines, Block::Thought);
    }

    /// A warning or an error: same as `output`, in red.
    pub fn error(&mut self, text: &str) {
        self.plain(text, ERROR_STYLE, "", Block::Text);
    }

    /// A failed tool call's own words, red, directly under the call: it is part
    /// of the call's block, so no blank line separates the two.
    pub fn fail(&mut self, text: &str) {
        self.fail_open(text, None);
    }

    /// The same, with what a click on those words opens: the whole result the
    /// one line only starts.
    pub fn fail_open(&mut self, text: &str, opens: Option<Arc<Detail>>) {
        if text.is_empty() {
            return;
        }
        self.flush();
        let lines: Vec<(Line<'static>, Option<Arc<Detail>>)> = split(text)
            .into_iter()
            .map(|line| {
                (
                    Line::styled(format!("    {line}"), ERROR_STYLE),
                    opens.clone(),
                )
            })
            .collect();
        if !lines.is_empty() {
            self.write_rows(lines, Block::Tool);
        }
    }

    /// `/new`: the transcript belongs to the session that just ended, so it
    /// goes with it and the viewport starts blank. The one place the transcript
    /// is erased: a session is a boundary.
    pub fn reset(&mut self) {
        self.dirty = true;
        // Collected markdown would otherwise join the new session's first
        // block; the transcript starts with no block to continue.
        self.md = markdown::Stream::new();
        self.thought = markdown::Stream::new();
        self.last = None;
        self.log.clear();
        self.refold();
        self.follow_tail();
        self.expanded = None;
        self.drop_selection();
        self.click = None;
        self.copied = None;
        self.menu = None;
        self.name.clear();
        self.status.clear();
        self.alert = None;
        self.queued.clear();
        // No `term.clear()`: clearing the log and marking dirty makes the next
        // repaint blank the old frame inside its synchronized update.
    }

    pub fn draw(&mut self) -> io::Result<()> {
        let size = self.term.size()?;
        let width = size.width.max(1);
        let height = size.height.max(1);
        let margin = PAD.min(width.saturating_sub(1));
        let cols = (width as usize).saturating_sub(2 * margin as usize).max(1);
        self.sync_rows(cols);
        // The candidates once per paint: the frame's height and the list both
        // ask for them, and a path token's list is a directory scan.
        let candidates = if self.menu.is_some() || self.recall.search.is_some() {
            (Vec::new(), 0)
        } else {
            self.hints()
        };
        let (total_rows, crow, ccol) = self.prompt_extent(cols);
        let layout = Frame::layout(
            height,
            self.mode(),
            self.shown_with(total_rows, candidates.0.len()),
        );
        self.spin_shown = layout.pending.height > 0;
        let top = height.saturating_sub(layout.height());
        let layout = layout.at(top);
        // The transcript's viewport is everything above the frame.
        let viewport = usize::from(top);
        let total = self.rows.len();
        let tail = total.saturating_sub(viewport);
        self.view = self.view.min(tail);
        if self.view == 0 {
            self.unseen = 0;
        }
        let start = tail - self.view;
        let end = (start + viewport).min(total);
        // A transcript shorter than the screen sits on the bottom of the
        // viewport, just above the frame, and grows up: the newest row is
        // always the one nearest the prompt.
        let vy = viewport.saturating_sub(end - start);
        // The rows as they are to be drawn: the selection reversed on the cells
        // it covers, which is the one thing the viewport adds to a row.
        let visible_rows: Vec<Line<'static>> = (start..end)
            .map(|row| {
                let line = self.rows[row].line.clone();
                match self.drag.map(|drag| drag.ends()) {
                    Some(((lo, lo_col), (hi, hi_col))) if (lo..=hi).contains(&row) => {
                        let edge = usize::MAX;
                        if (row == lo && lo_col == edge) || (row == hi && hi_col == edge) {
                            line
                        } else {
                            let from = if row == lo { lo_col } else { 0 };
                            let to = if row == hi { hi_col } else { edge };
                            reverse_cols(&line, from, to)
                        }
                    }
                    _ => line,
                }
            })
            .collect();
        // The cursor is the frame's: a buffer longer than the rows it composes
        // in scrolls to keep it, from the bottom of the box up.
        let edge = 2 * PROMPT_EDGE;
        let text_rows = layout.prompt.height.saturating_sub(edge).max(1) as usize;
        let first = (crow + 1).saturating_sub(text_rows);
        let shown_rows = text_rows.min(total_rows.saturating_sub(first));
        // Only the window the frame draws is laid out: a pasted megabyte is
        // counted, not allocated row by row.
        let visible_owned = prompt_window(&self.ed.buf, prompt_text_cols(cols), first, shown_rows);
        let visible = &visible_owned[..];
        let prompt_top = layout.prompt_top(visible.len() as u16 + edge);
        // A chooser's rows are its header and its entries; the window follows
        // the selection so the one the next step takes is on screen.
        let entries = layout.list.height.saturating_sub(1) as usize;
        self.menu_follow(entries);
        if let Some(menu) = &mut self.menu {
            menu.visible = entries;
        }
        let choosing = self.menu.is_some();
        let menu = self.menu.as_ref().filter(|_| entries > 0).map(|menu| {
            let start = menu.scroll;
            let end = (start + entries).min(menu.rows.len());
            (
                menu.header.clone(),
                menu.rows[start..end].to_vec(),
                menu.selected,
                menu.scroll,
            )
        });
        // The candidates take the list rows while nothing is being chosen, the
        // window following the selection. They sit above the prompt, bottom row
        // first, so the next candidate is always the one nearest what is typed.
        // A chooser that could not be drawn still suppresses them.
        let (hints, at) = if choosing {
            (Vec::new(), 0)
        } else {
            self.hint_rows_from(candidates.0, candidates.1)
        };
        let total_hints = hints.len();
        let fit = total_hints.min(layout.list.height as usize);
        let start_hint = if fit == 0 {
            0
        } else {
            at.saturating_sub(fit - 1).min(total_hints - fit)
        };
        let hints = &hints[start_hint..];
        let hints = &hints[..hints.len().min(fit)];
        // One box around every row the line wraps to, so a wrapped line reads
        // as one prompt with no glyph to carry from line to line. A drag in
        // the box reverses the cells it covers, laid out as the rows are now:
        // the span is char indices, so it rides along a rewrap.
        let pad = " ".repeat(PROMPT_PAD.min(cols.saturating_sub(1)));
        let dragged = self.prompt_drag().map(|(anchor, head)| {
            let (lo, hi) = if anchor <= head {
                (anchor, head)
            } else {
                (head, anchor)
            };
            let end = hi.0 + usize::from(hi.1);
            prompt_span(&prompt_map(&self.ed.buf, prompt_text_cols(cols)), lo.0, end)
        });
        let prompt_lines: Vec<Line<'static>> = visible
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let line = Line::raw(format!("{pad}{row}"));
                match dragged
                    .as_ref()
                    .and_then(|cells| cells.iter().find(|(r, _, _)| *r == first + i))
                {
                    // `reverse_cols` takes the last cell it covers, not the
                    // one past it.
                    Some((_, from, to)) => {
                        reverse_cols(&line, from + pad.len(), to + pad.len() - 1)
                    }
                    None => line,
                }
            })
            .collect();
        let queued = self.queued.clone();
        // The pending row, rendered apart from the status row: it carries the
        // spinner while the harness has something in flight.
        let pending = (layout.pending.height > 0).then(|| {
            clip(
                &format!("{} {}", SPINNER[self.spin % SPINNER.len()], self.status),
                cols,
            )
        });
        // The directory leads the row, so it is lifted out of the pieces that
        // fill its right: the caller lists it first, and it is the one piece
        // that does not join them.
        let (dir, pieces) = match self.info.first() {
            Some((Info::Dir, text)) => (Some(text.as_str()), &self.info[1..]),
            _ => (None, self.info.as_slice()),
        };
        // Not at the tail: the row says so, and how far back the viewport is.
        // It rides the status row, which is the only row the frame always
        // has, after the directory and the session's name.
        let tail = match self.view {
            0 => self.name.clone(),
            back => match self.name.as_str() {
                "" => format!("↑ {back}"),
                name => format!("↑ {back} · {name}"),
            },
        };
        let left = match dir {
            Some(dir) => format!("{dir}{SEP}{tail}"),
            None => tail.clone(),
        };
        let (name_cols, info_cols) = shared_row(&left, pieces, cols);
        let info = info_line(pieces, info_cols);
        let left = left_line(dir, &tail, name_cols);
        let alert = self.search_label().or_else(|| self.alert.clone());
        // The row above the box: what arrived while the viewport was held back
        // from the tail, and the key that takes the viewport down to it.
        let unseen = match self.unseen {
            0 => None,
            n => Some(format!("↓ {n} new · Ctrl+End")),
        };
        let mut cursor = Position::default();
        let box_height = (visible.len() as u16 + edge).min(layout.prompt.height);
        self.term.draw(|frame| {
            let screen = frame.area();
            let side = Rect {
                x: screen.x + margin,
                width: screen.width.saturating_sub(2 * margin),
                ..screen
            };
            let part = |r: Rect| {
                Rect {
                    y: r.y,
                    height: r.height,
                    ..side
                }
                .intersection(screen)
            };
            let line = |y: u16| {
                Rect {
                    y,
                    height: 1,
                    ..side
                }
                .intersection(screen)
            };
            for (i, row) in visible_rows.iter().cloned().enumerate() {
                frame.render_widget(Paragraph::new(row), line(vy as u16 + i as u16));
            }
            if let Some((header, entries, selected, scroll)) = &menu {
                frame.render_widget(
                    Paragraph::new(Line::styled(clip(header, cols), DIM)),
                    line(layout.list.y),
                );
                for (i, entry) in entries.iter().enumerate() {
                    let on = *selected == scroll + i;
                    let marker = if on { "▸ " } else { "  " };
                    let text = clip(entry, cols.saturating_sub(2));
                    frame.render_widget(
                        Paragraph::new(Line::styled(
                            format!("{marker}{text}"),
                            if on { PROMPT_STYLE } else { DIM },
                        )),
                        line(layout.list.y + 1 + i as u16),
                    );
                }
            }
            // Bottom-aligned in its rows, so a suggestion sits against the
            // prompt it completes.
            let first_hint = layout.list.bottom() - hints.len() as u16;
            for (i, hint) in hints.iter().enumerate() {
                let on = start_hint + i == at;
                let above = i == 0 && start_hint > 0;
                let below = i + 1 == hints.len() && start_hint + hints.len() < total_hints;
                let gutter = match (above, below) {
                    (true, true) => "↕",
                    (true, false) => "↑",
                    (false, true) => "↓",
                    (false, false) => " ",
                };
                frame.render_widget(
                    Paragraph::new(Line::styled(
                        format!(
                            "{gutter}{pad}{}",
                            clip(hint, cols.saturating_sub(PROMPT_EDGE as usize + pad.len()))
                        ),
                        if on { PROMPT_STYLE } else { DIM },
                    )),
                    line(first_hint + i as u16),
                );
            }
            // The box is the prompt's cyan, and the caution's yellow while
            // explore mode takes the tools away. A terminal too short for a
            // box's border rows around its text gets the text plain instead.
            let field = part(layout.prompt);
            let boxed = layout.prompt.height >= 3;
            if boxed {
                let outline = Outline::default()
                    .borders(Borders::ALL)
                    .border_set(symbols::border::PLAIN)
                    .border_style(if self.explore { CAUTION } else { PROMPT_STYLE });
                frame.render_widget(
                    Paragraph::new(prompt_lines).block(outline),
                    Rect {
                        y: prompt_top,
                        height: box_height,
                        ..field
                    }
                    .intersection(field)
                    .intersection(screen),
                );
            } else {
                let text: Vec<Line<'static>> = visible
                    .iter()
                    .map(|row| Line::raw(format!("{pad}{row}")))
                    .collect();
                frame.render_widget(Paragraph::new(text), field.intersection(screen));
            }
            // Above the box: the rows that arrived while the viewport was held
            // back, and the key that comes down to them. They take the blank
            // row the box keeps over itself — the frame's first row when there
            // is no list or queue above it — and nothing else draws there.
            if let Some(text) = &unseen {
                if layout.prompt.y > top {
                    frame.render_widget(
                        Paragraph::new(Line::styled(clip(text, cols), DIM)),
                        line(layout.prompt.y - 1),
                    );
                }
            }
            // The pending row: the harness's activity, spun and colored as
            // its own, one blank row above the queued lines.
            if let Some(text) = pending {
                frame.render_widget(
                    Paragraph::new(Line::styled(text, PENDING_STYLE)),
                    line(layout.pending.y),
                );
            }
            // One row per waiting line, oldest first, under the blank row that
            // keeps the stack off the transcript; the hint under them says what
            // takes them back.
            let shown_rows = layout.queued.height.saturating_sub(2) as usize;
            let hidden = queued.len().saturating_sub(shown_rows);
            for (i, waiting) in queued[hidden..].iter().enumerate() {
                let label = clip(&format!("Queued: {}", waiting.replace('\n', " ")), cols);
                frame.render_widget(
                    Paragraph::new(Line::styled(label, DIM)),
                    line(layout.queued.y + 1 + i as u16),
                );
            }
            // A queue squeezed to no rows is not drawn at all: a hint written
            // at its top row would land on the transcript above the frame.
            if !queued.is_empty() && layout.queued.height > 0 {
                frame.render_widget(
                    Paragraph::new(Line::styled(RECALL_HINT, DIM)),
                    line(layout.queued.bottom().saturating_sub(1)),
                );
            }
            // One row for the question, whole: the info row is metadata and
            // comes back when the question is answered.
            match &alert {
                Some(text) if layout.status.height > 0 => frame.render_widget(
                    Paragraph::new(Line::styled(clip(text, cols), CAUTION)),
                    line(layout.status.y),
                ),
                Some(_) => {}
                None if layout.status.height > 0 => {
                    frame.render_widget(Paragraph::new(left.clone()), line(layout.status.y));
                    frame.render_widget(
                        Paragraph::new(info.clone()).alignment(Alignment::Right),
                        line(layout.status.y),
                    );
                }
                None => {}
            }
            cursor = if boxed {
                let bottom = (prompt_top + box_height)
                    .saturating_sub(1)
                    .min(screen.bottom().saturating_sub(1));
                let row =
                    (prompt_top + PROMPT_EDGE + (crow.saturating_sub(first)) as u16).min(bottom);
                Position::new(
                    screen.x + margin + PROMPT_EDGE + pad.len() as u16 + ccol as u16,
                    row,
                )
            } else {
                let bottom = layout
                    .prompt
                    .y
                    .saturating_add(1)
                    .min(height)
                    .saturating_sub(1);
                let row = (layout.prompt.y + (crow.saturating_sub(first)) as u16).min(bottom);
                Position::new(screen.x + margin + pad.len() as u16 + ccol as u16, row)
            };
            frame.set_cursor_position(cursor);
        })?;
        self.dirty = false;
        Ok(())
    }

    /// Paint only when something changed. This is what the loops call: a setter
    /// marks the screen dirty, so no caller has to remember a draw.
    pub fn repaint(&mut self) {
        if self.spin_step() {
            self.dirty = true;
        }
        if self.dirty {
            self.term.sync(true);
            let _ = self.draw();
            self.term.sync(false);
        }
        if let Some(bytes) = self.notice.take() {
            self.term.emit(&bytes);
        }
    }

    /// Advance the pending row's spinner off the clock while there is a status
    /// to spin. A changed glyph is a change to paint; a streaming turn paints
    /// many frames a second and must not spin it faster than the clock does.
    fn spin_step(&mut self) -> bool {
        if self.status.is_empty() || !self.spin_shown {
            return false;
        }
        let step = (self.spin_epoch.elapsed().as_millis() / SPIN_MS) as usize % SPINNER.len();
        if step == self.spin {
            return false;
        }
        self.spin = step;
        true
    }

    /// Queue an escape for the next repaint: a notification, or the
    /// clipboard's OSC 52. It is not a row: the cursor stays put, so the frame
    /// is what it was.
    pub fn notify(&mut self, bytes: String) {
        // One slot, but escapes are standalone: a copy and a turn's
        // notification both go out, in the order they were queued.
        self.notice = Some(self.notice.take().unwrap_or_default() + &bytes);
    }

    /// The text the last mouse drag copied, as it was left: Alt+Q quotes this
    /// rather than asking the host for a selection axe made itself.
    pub fn copied(&self) -> Option<&str> {
        self.copied.as_deref()
    }

    /// Whether a row is open in place: the caller must let Esc close it rather
    /// than take it for its own.
    pub fn detail_open(&self) -> bool {
        self.expanded.is_some()
    }

    /// A click on a transcript row: a row that carries a detail opens it under
    /// itself, and an already open one closes. Nothing else answers.
    fn click(&mut self, row: usize) {
        let Some(item) = self.rows.get(row).map(|row| row.item) else {
            return;
        };
        if self.expanded == Some(item) {
            self.collapse();
            return;
        }
        if self.log.get(item).is_some_and(|item| item.opens.is_some()) {
            self.expanded = Some(item);
            self.refold();
            self.dirty = true;
        }
    }

    /// Put the detail away and put the transcript back as it was.
    fn collapse(&mut self) {
        self.expanded = None;
        self.refold();
        self.dirty = true;
    }

    /// The page as it is laid out: the frame's top row, and the index of the
    /// first transcript row the viewport shows. `None` until the terminal has a
    /// size.
    fn viewport(&mut self) -> Option<(u16, usize, u16)> {
        let size = self.term.size().ok()?;
        let cols = self.cols();
        self.sync_rows(cols);
        let (rows, _, _) = self.prompt_extent(cols);
        let height = size.height.max(1);
        let layout = Frame::layout(height, self.mode(), self.shown(rows));
        let top = height.saturating_sub(layout.height());
        let viewport = usize::from(top);
        let tail = self.rows.len().saturating_sub(viewport);
        let view = self.view.min(tail);
        let start = tail - view;
        let shown = (start + viewport).min(self.rows.len()) - start;
        Some((top, start, top.saturating_sub(shown as u16)))
    }

    /// A mouse event. The wheel scrolls the transcript, a drag selects the rows
    /// it crosses and copies them on release, a click opens what a row
    /// carries. The same over the prompt box selects and copies the line being
    /// typed, a click there putting the cursor where it landed, and a middle
    /// click pasting the host's selection there. Shift+drag is the host's
    /// selection, not axe's, so it only drops axe's.
    pub fn mouse(&mut self, mouse: MouseEvent) {
        // The frame is not a widget: the mouse is the transcript's — save the
        // prompt box, whose cells are the line being typed.
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.scroll(WHEEL as isize);
                return;
            }
            MouseEventKind::ScrollDown => {
                self.scroll(-(WHEEL as isize));
                return;
            }
            _ => {}
        }
        let Some((top, start, vy)) = self.viewport() else {
            return;
        };
        let margin = self.margin();
        // A cell in the margin is no cell of the row's text: a drag that starts
        // or ends there takes nothing of that row.
        let col = |column: u16| column.checked_sub(margin).map_or(usize::MAX, usize::from);
        let field = self.prompt_field();
        let prompt_at = |screen: &Screen, row: u16, column: u16| {
            field
                .as_ref()
                .and_then(|f| screen.prompt_at(f, row, column))
        };
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.drop_selection();
                self.pdrag = None;
                if mouse.modifiers.contains(KeyModifiers::SHIFT) {
                    self.click = None;
                    self.dirty = true;
                    return;
                }
                let (clicks, was) = self.clicks(&mouse);
                if let Some(at) = prompt_at(self, mouse.row, mouse.column) {
                    if clicks > 1 {
                        // A double click takes the word under the pointer, a
                        // third press its line, as a terminal's selection does.
                        if let Some((lo, hi)) = prompt_word_span(&self.ed.buf, at.0, clicks >= 3) {
                            self.pdrag = Some((self.ed.buf.clone(), (lo, true), (hi - 1, true)));
                        }
                    } else {
                        self.pdrag = Some((self.ed.buf.clone(), at, at));
                    }
                    self.dirty = true;
                    return;
                }
                if clicks > 1 {
                    // The word under the pointer, not a detail: what the first
                    // click opened closes again, and the word is the one that
                    // was under the pointer before the rows moved.
                    if self.expanded.is_some() {
                        self.collapse();
                    }
                    let at = match was {
                        Some(at) => Some(at),
                        None => self
                            .viewport()
                            .filter(|&(top, _, vy)| mouse.row >= vy && mouse.row < top)
                            .map(|(_, start, vy)| {
                                (start + usize::from(mouse.row - vy), col(mouse.column))
                            }),
                    };
                    // The rows the collapse put back are laid out again on the
                    // way in, not at the next paint.
                    let cols = self.cols();
                    self.sync_rows(cols);
                    if let Some((row, column)) = at.filter(|&(_, c)| c != usize::MAX) {
                        if let Some(c) = self.click.as_mut() {
                            c.at_row = Some((row, column));
                        }
                        let cols = self
                            .rows
                            .get(row)
                            .and_then(|row| word_cols(&row.line, column, clicks >= 3));
                        if let Some((lo, hi)) = cols {
                            self.drag = Some(Drag {
                                anchor: (row, lo),
                                head: (row, hi),
                            });
                        }
                    }
                    self.dirty = true;
                    return;
                }
                if mouse.row < vy || mouse.row >= top {
                    self.dirty = true;
                    return;
                }
                let at = (start + usize::from(mouse.row - vy), col(mouse.column));
                if let Some(c) = self.click.as_mut() {
                    c.at_row = Some(at);
                }
                self.drag = Some(Drag {
                    anchor: at,
                    head: at,
                });
                self.dirty = true;
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                // The pointer moved between press and release: that is a drag,
                // and no part of a double click.
                self.click = None;
                if let Some((anchor, _)) = self.prompt_drag() {
                    if let Some(at) = prompt_at(self, mouse.row, mouse.column) {
                        self.pdrag = Some((self.ed.buf.clone(), anchor, at));
                        self.dirty = true;
                    }
                    return;
                }
                let Some(drag) = &mut self.drag else { return };
                if mouse.row < vy || mouse.row >= top {
                    return;
                }
                drag.head = (start + usize::from(mouse.row - vy), col(mouse.column));
                self.dirty = true;
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some((anchor, head)) = self.prompt_drag() {
                    if anchor == head {
                        // A click is no selection: the cursor goes where it
                        // landed, as every input field answers a click.
                        self.pdrag = None;
                        self.ed.cursor = anchor.0;
                    } else {
                        // The span runs from the earlier boundary to the later
                        // one and takes the char under the later cell: a drag
                        // covers the chars its cells cross, whichever way it
                        // went.
                        let (lo, hi) = if anchor <= head {
                            (anchor, head)
                        } else {
                            (head, anchor)
                        };
                        let end = hi.0 + usize::from(hi.1);
                        let text: String =
                            self.ed.buf.chars().skip(lo.0).take(end - lo.0).collect();
                        if !text.is_empty() {
                            // A test screen has no clipboard, and must not reach one.
                            if matches!(self.term, Term::Real { .. }) {
                                crate::clip::copy(&text);
                            }
                            self.notify(crate::clip::osc52(
                                &text,
                                std::env::var_os("TMUX").is_some(),
                            ));
                            self.copied = Some(text);
                        } else {
                            // A span that covers no char is no selection, and
                            // what an earlier drag copied does not outlive it.
                            self.pdrag = None;
                            self.copied = None;
                        }
                    }
                    self.dirty = true;
                    return;
                }
                let Some(drag) = self.drag else { return };
                if drag.anchor == drag.head {
                    // A click is no selection: nothing is copied, and the
                    // clipboard is left as it was. What the row opens, when it
                    // opens anything, opens in place.
                    self.drop_selection();
                    self.click(drag.anchor.0);
                    return;
                }
                let text = self.selected_text(drag);
                if !text.is_empty() {
                    // A test screen has no clipboard, and must not reach one.
                    if matches!(self.term, Term::Real { .. }) {
                        crate::clip::copy(&text);
                    }
                    self.notify(crate::clip::osc52(
                        &text,
                        std::env::var_os("TMUX").is_some(),
                    ));
                    self.copied = Some(text);
                } else {
                    self.drop_selection();
                }
                self.dirty = true;
            }
            MouseEventKind::Down(MouseButton::Middle) => {
                // X11's middle click pastes the host's selection where it
                // landed: the text joins the line at the click, as if typed
                // there.
                let Some(at) = prompt_at(self, mouse.row, mouse.column) else {
                    return;
                };
                // A test screen has no clipboard, and must not reach one.
                if !matches!(self.term, Term::Real { .. }) {
                    return;
                }
                let Some(text) = crate::clip::selection() else {
                    return;
                };
                self.drop_selection();
                self.pdrag = None;
                self.ed.cursor = at.0;
                self.insert_text(&text);
            }
            _ => {}
        }
    }

    /// The blank cells at each edge, as `draw` lays them out.
    fn margin(&self) -> u16 {
        let width = self.term.size().map(|s| s.width).unwrap_or(80).max(1);
        PAD.min(width.saturating_sub(1))
    }

    /// The text a drag covers: one line per row, from the earlier end to the
    /// later, cut at the columns the drag started and ended on.
    fn selected_text(&self, drag: Drag) -> String {
        let ((lo, lo_col), (hi, hi_col)) = drag.ends();
        let mut out = Vec::new();
        for row in lo..=hi.min(self.rows.len().saturating_sub(1)) {
            if row >= self.rows.len() {
                break;
            }
            let line = &self.rows[row].line;
            // An end in the margin is no cell of the row's text: the row holds
            // nothing of the selection.
            let edge = usize::MAX;
            if (row == lo && lo_col == edge) || (row == hi && hi_col == edge) {
                out.push(String::new());
                continue;
            }
            let from = if row == lo { lo_col } else { 0 };
            let to = if row == hi { hi_col } else { usize::MAX };
            out.push(slice_cols(line, from, to).trim_end().to_string());
        }
        out.join("\n").trim_end().to_string()
    }

    /// How many clicks in a row a press is: the same cell pressed again within
    /// `DOUBLE` counts one higher, up to a triple. The press is remembered for
    /// the next one.
    fn clicks(&mut self, mouse: &MouseEvent) -> (u8, Option<(usize, usize)>) {
        let now = Instant::now();
        let (count, was) = match self.click {
            Some(c)
                if (c.column, c.row) == (mouse.column, mouse.row)
                    && now.duration_since(c.at) <= DOUBLE =>
            {
                ((c.count + 1).min(3), c.at_row)
            }
            _ => (1, None),
        };
        self.click = Some(Click {
            at: now,
            column: mouse.column,
            row: mouse.row,
            count,
            at_row: None,
        });
        (count, was)
    }

    /// The drag inside the prompt box, as the boundaries the press and the
    /// pointer stand on, when the line is what it was when the drag began: an
    /// edit rewraps the rows, so it takes the selection with it.
    fn prompt_drag(&mut self) -> Option<(Boundary, Boundary)> {
        if self
            .pdrag
            .as_ref()
            .is_some_and(|(buf, _, _)| *buf != self.ed.buf)
        {
            self.pdrag = None;
        }
        self.pdrag
            .as_ref()
            .map(|(_, anchor, head)| (*anchor, *head))
    }

    /// The prompt box as the next `draw` lays it out: the screen row its first
    /// text row sits on, the wrapped rows the box scrolls past, how many it
    /// shows, the screen column a row's text starts at, and the cells a row
    /// holds. The box scrolls from the bottom up around the cursor, so the
    /// first row depends on where the cursor is.
    fn prompt_field(&mut self) -> Option<PromptField> {
        let size = self.term.size().ok()?;
        let height = size.height.max(1);
        let cols = self.cols();
        self.sync_rows(cols);
        let (rows, crow, _) = self.prompt_extent(cols);
        let layout = Frame::layout(height, self.mode(), self.shown(rows));
        let layout = layout.at(height.saturating_sub(layout.height()));
        let edge = 2 * PROMPT_EDGE;
        let text_rows = layout.prompt.height.saturating_sub(edge).max(1) as usize;
        let first = (crow + 1).saturating_sub(text_rows);
        let shown = (first + text_rows).min(rows) - first;
        let pad = u16::try_from(PROMPT_PAD.min(cols.saturating_sub(1))).unwrap_or(0);
        Some(PromptField {
            y: layout.prompt_top(shown as u16 + edge) + PROMPT_EDGE,
            first,
            shown,
            x: self.margin() + PROMPT_EDGE + pad,
            cells: prompt_text_cols(cols),
        })
    }

    /// Where a press or the pointer in the prompt box lands in the buffer, as
    /// a boundary between chars: the char the cell covers — its index, and
    /// that it covers one — or the row's end past its last cell. A column left
    /// of the row's text is no cell of the line, and so is a row the box does
    /// not show: the outline, the padding and the frame around them are not
    /// the line's.
    fn prompt_at(&self, field: &PromptField, row: u16, column: u16) -> Option<Boundary> {
        let i = usize::from(row.checked_sub(field.y)?);
        if i >= field.shown {
            return None;
        }
        let cell = usize::from(column.checked_sub(field.x)?);
        let map = prompt_map(&self.ed.buf, field.cells);
        Some(prompt_boundary(&map, self.ed.len(), field.first + i, cell))
    }

    /// Drop the selection and the text it copied.
    fn drop_selection(&mut self) {
        let had = self.drag.take().is_some() | self.copied.take().is_some();
        if had {
            self.dirty = true;
        }
    }

    /// The terminal changed under us: the next repaint is not optional.
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    /// Give the terminal back: leave the alternate screen, stop the mouse
    /// reporting and leave raw mode.
    pub fn close(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        // The hook is the screen's only while it holds the terminal.
        restore_hook();
        #[cfg(test)]
        if matches!(self.term, Term::Test(_)) {
            return;
        }
        match &mut self.term {
            Term::Real { term, paint } => {
                paint.hold(false);
                let _ = term.backend_mut().write_all(MOUSE_OFF.as_bytes());
                let _ = execute!(
                    term.backend_mut(),
                    PopKeyboardEnhancementFlags,
                    DisableBracketedPaste,
                    terminal::LeaveAlternateScreen,
                    cursor::Show
                );
                let _ = term.flush();
            }
            #[cfg(test)]
            Term::Test(_) => {}
        }
        ratatui::restore();
        crate::text::screen_owns_terminal(false);
    }

    fn insert_char(&mut self, c: char) {
        // Typing is the user back at the prompt: the viewport follows the tail.
        self.follow_tail();
        // Typing at startup is the choice: the session begins fresh and the
        // chooser's list goes with it.
        if self
            .menu
            .as_ref()
            .map(|menu| menu.collapse_on_type)
            .unwrap_or(false)
        {
            self.clear_menu(false);
            self.dirty = true;
        }
        self.ed.insert_char(c);
    }

    /// Text from a paste, newlines and all: it joins the buffer as it is, so a
    /// pasted block is one submission, not one per line.
    pub fn insert_text(&mut self, text: &str) {
        self.dirty = true;
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        if text.is_empty() {
            return;
        }
        self.follow_tail();
        if self
            .menu
            .as_ref()
            .map(|menu| menu.collapse_on_type)
            .unwrap_or(false)
        {
            self.clear_menu(false);
            self.dirty = true;
        }
        self.ed.insert_text(&text);
    }

    fn fresh(&mut self) -> bool {
        if !self
            .selection
            .as_ref()
            .is_some_and(|sel| sel.belongs(&self.ed.buf))
        {
            let matches = self.candidates();
            self.selection = if matches.is_empty() {
                None
            } else {
                Some(Selection {
                    typed: self.ed.buf.clone(),
                    matches,
                    at: 0,
                })
            };
        }
        self.selection.is_some()
    }

    /// An arrow: move the marker one row, wrapping at both ends. The line is
    /// left exactly as typed.
    fn mark(&mut self, delta: isize) {
        if !self.fresh() {
            return;
        }
        if let Some(sel) = &mut self.selection {
            let n = sel.matches.len() as isize;
            sel.at = (sel.at as isize + delta).rem_euclid(n) as usize;
        }
    }

    /// Tab: put the marked candidate on the line. When the line already holds
    /// it the marker steps on first, so Tab walks the list.
    fn complete(&mut self) {
        if !self.fresh() {
            return;
        }
        let Some(sel) = &self.selection else { return };
        let n = sel.matches.len();
        let at = if sel.matches[sel.at] == self.ed.buf {
            (sel.at + 1) % n
        } else {
            sel.at
        };
        let lone = n == 1;
        let forced = self.at_path();
        let mut line = sel.matches[at].clone();
        let tail = self.ed.len() - token_span(&self.ed.buf, self.ed.cursor).1;
        if lone && tail == 0 && !forced && !line.ends_with('/') {
            line.push(' ');
        }
        let after = line.chars().count().saturating_sub(tail);
        self.ed.buf = line;
        self.ed.cursor = after;
        if lone {
            self.selection = None;
        } else if let Some(sel) = &mut self.selection {
            sel.at = at;
            sel.typed = self.ed.buf.clone();
        }
    }

    /// Remember a submitted line, unless it is a blank, a leading space or a
    /// repeat of the newest. Returns whether it became a step, which is the
    /// rule `append_history_file` reads too.
    pub fn remember(&mut self, line: &str) -> bool {
        if line.trim().is_empty() || line.starts_with(' ') {
            return false;
        }
        if self.recall.history.last().map(String::as_str) == Some(line) {
            return false;
        }
        self.recall.history.push(line.to_string());
        true
    }

    /// An arrow over the candidates when the line put some under the prompt,
    /// and over the history when it did not.
    fn arrow(&mut self, older: bool) {
        if self.fresh() {
            self.mark(if older { -1 } else { 1 });
        } else {
            self.recall_move(older);
        }
    }

    /// Up and Down walk the history: the first step saves the line, the last
    /// one down gives it back.
    fn recall_move(&mut self, older: bool) {
        let len = self.recall.history.len();
        if len == 0 {
            return;
        }
        if older {
            let at = match self.recall.at {
                None => {
                    self.recall.draft = std::mem::take(&mut self.ed.buf);
                    0
                }
                Some(at) => (at + 1).min(len - 1),
            };
            self.recall.at = Some(at);
            self.show_recall(at);
        } else {
            match self.recall.at {
                None => {}
                Some(0) => {
                    self.recall.at = None;
                    self.ed.buf = std::mem::take(&mut self.recall.draft);
                    self.ed.cursor = self.ed.len();
                }
                Some(at) => {
                    self.recall.at = Some(at - 1);
                    self.show_recall(at - 1);
                }
            }
        }
    }

    /// One entry on the line, cursor at its end.
    fn show_recall(&mut self, at: usize) {
        let index = self.recall.history.len() - 1 - at;
        self.ed.buf = self.recall.history[index].clone();
        self.ed.cursor = self.ed.len();
    }

    /// Ctrl+R: search the history backwards. The line previews the match; the
    /// query rides on the row under the prompt, where the ESC offer goes.
    fn start_search(&mut self) {
        if self.recall.history.is_empty() || self.menu.is_some() {
            return;
        }
        if self.recall.search.is_none() {
            self.recall.draft = self.ed.buf.clone();
        }
        self.recall.at = None;
        self.recall.search = Some((String::new(), None));
    }

    /// The keys a reverse search takes, or `None` when the key ends it and
    /// belongs to the line.
    fn search_key(&mut self, key: KeyEvent) -> Option<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Enter => {
                self.recall.search = None;
                Some(Action::None)
            }
            KeyCode::Esc => {
                self.ed.buf = std::mem::take(&mut self.recall.draft);
                self.ed.cursor = self.ed.len();
                self.recall.search = None;
                Some(Action::None)
            }
            KeyCode::Backspace => {
                if let Some((query, _)) = &mut self.recall.search {
                    query.pop();
                }
                self.search_refresh(false);
                Some(Action::None)
            }
            KeyCode::Char('r') if ctrl => {
                self.search_refresh(true);
                Some(Action::None)
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                if let Some((query, _)) = &mut self.recall.search {
                    query.push(c);
                }
                self.search_refresh(false);
                Some(Action::None)
            }
            _ => None,
        }
    }

    /// Look for the query from the newest (`older` false) or above the match
    /// the search already found. An empty query gives the draft back.
    fn search_refresh(&mut self, older: bool) {
        let Some((query, at)) = self.recall.search.take() else {
            return;
        };
        let mut at = at;
        if query.is_empty() {
            at = None;
            self.ed.buf = self.recall.draft.clone();
            self.ed.cursor = self.ed.len();
        } else {
            let needle = query.to_lowercase();
            let end = if older {
                at.unwrap_or(self.recall.history.len())
            } else {
                self.recall.history.len()
            };
            let found = self.recall.history[..end]
                .iter()
                .rposition(|line| line.to_lowercase().contains(&needle));
            if let Some(index) = found {
                at = Some(index);
                self.ed.buf = self.recall.history[index].clone();
                self.ed.cursor = self.ed.len();
            }
        }
        self.recall.search = Some((query, at));
    }

    /// The search's row: the query, and which match of how many, newest first.
    fn search_label(&self) -> Option<String> {
        let (query, at) = self.recall.search.as_ref()?;
        if query.is_empty() {
            return Some("reverse-i-search: (type to search)".to_string());
        }
        Some(match at {
            Some(index) => {
                let needle = query.to_lowercase();
                let hits = |lines: &[String]| {
                    lines
                        .iter()
                        .filter(|line| line.to_lowercase().contains(&needle))
                        .count()
                };
                let total = hits(&self.recall.history);
                format!(
                    "reverse-i-search: {query} [{}/{}]",
                    hits(&self.recall.history[*index..]),
                    total
                )
            }
            None => format!("reverse-i-search: {query} (no match)"),
        })
    }

    /// Enter runs the marked row: the command the arrows stepped to, or the
    /// first one when the list was never stepped through.
    fn take_marked(&mut self) {
        if self.menu_active() || !self.command_line() {
            return;
        }
        let (hints, at) = self.hints();
        let Some(line) = hints.get(at) else {
            return;
        };
        if *line == self.ed.buf {
            return;
        }
        self.ed.buf = line.clone();
        self.ed.cursor = self.ed.len();
    }

    /// Whether the token at the cursor asks for a path with `@`: its list is
    /// open until Enter takes a path from it.
    fn at_path(&self) -> bool {
        if self.command_line() {
            return false;
        }
        let (start, _) = token_span(&self.ed.buf, self.ed.cursor);
        self.ed.buf.chars().nth(start) == Some('@')
    }

    /// Enter on an `@` list: the marked path goes on the line without its `@`,
    /// followed by a space when nothing comes after it, and the list closes.
    fn take_path(&mut self) -> bool {
        if self.menu_active() || !self.at_path() {
            return false;
        }
        let (hints, at) = self.hints();
        let Some(line) = hints.get(at) else {
            return false;
        };
        let (start, end) = token_span(&self.ed.buf, self.ed.cursor);
        let tail = self.ed.len() - end;
        let mut chars: Vec<char> = line.chars().collect();
        if chars.get(start) == Some(&'@') {
            chars.remove(start);
        }
        if tail == 0 {
            chars.push(' ');
        }
        self.ed.cursor = chars.len() - tail;
        self.ed.buf = chars.into_iter().collect();
        self.selection = None;
        true
    }

    /// The candidates for the line: the caller's slash menu on a command line,
    /// or its path completer everywhere else.
    fn candidates(&self) -> Vec<String> {
        if self.command_line() {
            let commands = match &self.slash {
                Some(complete) => complete(&self.ed.buf, self.ed.cursor),
                None => Vec::new(),
            };
            if !commands.is_empty() {
                return commands;
            }
            // A `/`-leading first token that matches no command may be a path:
            // `/usr` completes as a directory, not as a command name.
            return match self.complete {
                Some(complete) => complete(&self.ed.buf, self.ed.cursor),
                None => Vec::new(),
            };
        }
        match self.complete {
            Some(complete) => complete(&self.ed.buf, self.ed.cursor),
            None => Vec::new(),
        }
    }

    /// Whether the line is a slash command rather than a path: it starts with
    /// `/` and its first word holds no second one.
    fn command_line(&self) -> bool {
        let Some(rest) = self.ed.buf.strip_prefix('/') else {
            return false;
        };
        let word = rest.split_whitespace().next().unwrap_or("");
        !word.contains('/')
    }

    /// The candidates to list under the prompt and which row the marker is on.
    fn hints(&self) -> (Vec<String>, usize) {
        if self.recall.search.is_some() {
            return (Vec::new(), 0);
        }
        match &self.selection {
            Some(sel) if sel.belongs(&self.ed.buf) => (sel.matches.clone(), sel.at),
            _ => (self.candidates(), 0),
        }
    }

    /// `hint_rows_from` over fresh candidates, for the tests.
    #[cfg(test)]
    fn hint_rows(&self) -> (Vec<String>, usize) {
        let (hints, at) = self.hints();
        self.hint_rows_from(hints, at)
    }

    /// The rows the list shows and the row the marker is on, over candidates
    /// already computed: a command is the whole line, while a path is the span
    /// the completion rewrites, found once per paint and not per row.
    fn hint_rows_from(&self, hints: Vec<String>, at: usize) -> (Vec<String>, usize) {
        if self.command_line() {
            return (hints, at);
        }
        let (start, end) = token_span(&self.ed.buf, self.ed.cursor);
        let tail = self.ed.buf.chars().count().saturating_sub(end);
        (
            hints
                .iter()
                .map(|candidate| {
                    let chars: Vec<char> = candidate.chars().collect();
                    let stop = chars.len().saturating_sub(tail).max(start);
                    let shown: String = chars[start.min(stop)..stop].iter().collect();
                    shown.strip_prefix('@').map(str::to_string).unwrap_or(shown)
                })
                .collect(),
            at,
        )
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.close();
    }
}

// ---- layout and painting ----

/// The rows a detail lays out as, opened under the row it came from: its title,
/// then its text, indented under the tool block's hang and dim.
fn detail_rows(detail: &Detail, cols: usize) -> Vec<Line<'static>> {
    let gutter = " ".repeat(TOOL_HANG);
    let mut out = vec![Line::styled(format!("{gutter}{}", detail.title), DIM)];
    for line in detail.text.lines() {
        let text = format!("{gutter}{line}");
        out.extend(wrap(Line::styled(text, DIM), cols, TOOL_HANG));
    }
    if out.len() == 1 {
        out.push(Line::styled(gutter, DIM));
    }
    out
}

/// One row of a buffer as text, without the padding to the screen width.
#[cfg(test)]
fn row_text(cells: &[Cell]) -> String {
    cells
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// A row as a terminal may show it: a control byte or an invisible format mark
/// in a model's prose, a command's output or a title would paint or reorder the
/// screen, so it is dropped, as `text::displayable` and `text::terminal_safe`
/// drop it — the screen and the pipe carry the same characters.
fn sanitised(line: Line<'static>) -> Line<'static> {
    if !line
        .spans
        .iter()
        .any(|span| span.content.chars().any(|c| !crate::text::shows(c)))
    {
        return line;
    }
    let spans = line
        .spans
        .into_iter()
        .map(|span| {
            let text: String = span
                .content
                .chars()
                .filter(|c| crate::text::shows(*c))
                .collect();
            Span::styled(text, span.style)
        })
        .collect();
    Line { spans, ..line }
}

/// A wrapped row as one plain string, trailing space gone.
#[cfg(test)]
fn line_text(line: &Line<'static>) -> String {
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    text.trim_end().to_string()
}

/// Lay the prompt buffer out at `width` cells. Returns the rows and the cursor
/// as (row, column). A buffer that fills a row to its last cell puts the cursor
/// on the next, empty one: the text broke there, so the cursor did too.
#[cfg(test)]
fn prompt_layout(buf: &str, cursor: usize, width: usize) -> (Vec<String>, (u16, u16)) {
    let (rows, crow, ccol) = prompt_extent(buf, cursor, width);
    (
        prompt_window(buf, width, 0, rows),
        (crow as u16, ccol as u16),
    )
}

/// How many rows the prompt wraps to, and the cursor's row and column: one
/// pass with no string built, so a long paste costs no allocations to lay
/// out what the frame will not show.
fn prompt_extent(buf: &str, cursor: usize, width: usize) -> (usize, usize, usize) {
    let limit = width.max(1);
    let len = buf.chars().count();
    let mut row = 0usize;
    let mut col = 0usize;
    let mut at = (0usize, 0usize);
    for (i, ch) in buf.chars().enumerate() {
        if ch == '\n' {
            if i == cursor {
                at = (row, col);
            }
            row += 1;
            col = 0;
            continue;
        }
        // A tab reaches the next stop, as the echo expands it, so the box and
        // the transcript agree about the same characters.
        if ch == '\t' {
            if col >= limit {
                row += 1;
                col = 0;
            }
            if i == cursor {
                at = (row, col);
            }
            let mut left = TAB - col % TAB;
            while left > 0 {
                if col >= limit {
                    row += 1;
                    col = 0;
                }
                let take = left.min(limit - col);
                col += take;
                left -= take;
            }
            continue;
        }
        // A control character occupies no cell on screen; draw a space so the
        // cursor column and the rendered row agree.
        let ch = if ch.is_control() { ' ' } else { ch };
        let cells = ch.width().unwrap_or(1);
        if col > 0 && col + cells > limit {
            row += 1;
            col = 0;
        }
        if i == cursor {
            at = (row, col);
        }
        col += cells;
    }
    if cursor >= len {
        at = (row, col);
        if col >= limit {
            row += 1;
            at = (row, 0);
        }
    }
    (row + 1, at.0, at.1)
}

/// The rows `first..first+count` of the wrapped prompt, built for the frame's
/// window only: the rows above and below are counted, never allocated.
fn prompt_window(buf: &str, width: usize, first: usize, count: usize) -> Vec<String> {
    let limit = width.max(1);
    let end_row = first + count;
    let mut rows: Vec<String> = Vec::new();
    let mut row = 0usize;
    let mut col = 0usize;
    let put = |rows: &mut Vec<String>, row: usize, text: &str| {
        if row >= first && row < end_row {
            let at = row - first;
            while rows.len() <= at {
                rows.push(String::new());
            }
            rows[at].push_str(text);
        }
    };
    for ch in buf.chars() {
        if ch == '\n' {
            row += 1;
            col = 0;
            continue;
        }
        if ch == '\t' {
            if col >= limit {
                row += 1;
                col = 0;
            }
            let mut left = TAB - col % TAB;
            while left > 0 {
                if col >= limit {
                    row += 1;
                    col = 0;
                }
                let take = left.min(limit - col);
                if row >= first && row < end_row {
                    let spaces = " ".repeat(take);
                    put(&mut rows, row, &spaces);
                }
                col += take;
                left -= take;
            }
            continue;
        }
        let ch = if ch.is_control() { ' ' } else { ch };
        let cells = ch.width().unwrap_or(1);
        if col > 0 && col + cells > limit {
            row += 1;
            col = 0;
        }
        let mut bytes = [0u8; 4];
        let text = ch.encode_utf8(&mut bytes);
        let in_window = row >= first && row < end_row;
        if in_window {
            put(&mut rows, row, text);
        } else {
            let _ = text;
        }
        col += cells;
    }
    while rows.len() < count {
        rows.push(String::new());
    }
    rows.truncate(count);
    rows
}

/// The cells a row of the prompt box holds, after the outline and the padding
/// take theirs: the width `prompt_layout` wraps the buffer to.
fn prompt_text_cols(cols: usize) -> usize {
    cols.saturating_sub(2 * (PROMPT_EDGE as usize + PROMPT_PAD))
        .max(1)
}

/// One char of the buffer as the prompt box wraps it: its index, the row and
/// the cell it starts at, and the cells it takes. A newline takes no cell: it
/// ends its row, and the char after it starts the next.
#[derive(Clone, Copy)]
struct PromptChar {
    index: usize,
    row: usize,
    cell: usize,
    cells: usize,
}

/// The buffer's chars placed as `prompt_layout` places them, for the mouse to
/// map between the box's cells and the buffer's chars.
struct PromptMap {
    chars: Vec<PromptChar>,
    /// The char index of the newline that ends each row, when one does: a row
    /// a wrap ends has none, and so does the buffer's last row. A row's end is
    /// its break, not the next row's first char — that is where the cursor a
    /// click past the row's last cell lands.
    breaks: Vec<Option<usize>>,
}

fn prompt_map(buf: &str, width: usize) -> PromptMap {
    let limit = width.max(1);
    let mut chars = Vec::new();
    let mut breaks = vec![None];
    let mut row = 0;
    let mut cell = 0;
    for (index, ch) in buf.chars().enumerate() {
        if ch == '\n' {
            breaks[row] = Some(index);
            row += 1;
            cell = 0;
            breaks.push(None);
            continue;
        }
        // A tab reaches the next stop, wrapped over as many rows as the cells
        // need, exactly as `prompt_layout` lays it out.
        if ch == '\t' {
            let mut left = TAB - cell % TAB;
            while left > 0 {
                if cell >= limit && cell > 0 {
                    row += 1;
                    cell = 0;
                    breaks.push(None);
                }
                let take = left.min(limit - cell);
                chars.push(PromptChar {
                    index,
                    row,
                    cell,
                    cells: take,
                });
                cell += take;
                left -= take;
            }
            continue;
        }
        // A control character occupies no cell on screen; `prompt_layout`
        // draws a space for it, one cell wide.
        let cells = if ch.is_control() {
            1
        } else {
            ch.width().unwrap_or(1)
        };
        if cell > 0 && cell + cells > limit {
            row += 1;
            cell = 0;
            breaks.push(None);
        }
        chars.push(PromptChar {
            index,
            row,
            cell,
            cells,
        });
        cell += cells;
    }
    PromptMap { chars, breaks }
}

/// Where a cell of a wrapped row lands in the buffer, as a boundary between
/// chars: the char the cell covers — its index, and that it covers one — or,
/// past the row's last cell or on a row that holds none, the row's end: the
/// break that ends the row when one does, the next row's first char when a
/// wrap does, and the buffer's end past the last row.
fn prompt_boundary(map: &PromptMap, len: usize, row: usize, cell: usize) -> Boundary {
    for c in &map.chars {
        if c.row > row {
            break;
        }
        if c.row == row && cell < c.cell + c.cells {
            return (c.index, true);
        }
    }
    let end = map
        .breaks
        .get(row)
        .copied()
        .flatten()
        .or_else(|| map.chars.iter().find(|c| c.row == row + 1).map(|c| c.index))
        .unwrap_or(len);
    (end, false)
}

/// The row and the cell a char index of the buffer stands at, wrapped as the
/// box shows it: where a span of chars ends on the row it lands on.
fn prompt_pos(map: &PromptMap, at: usize) -> (usize, usize) {
    let mut pos = (0, 0);
    for c in &map.chars {
        if c.index >= at {
            return (c.row, c.cell);
        }
        pos = (c.row, c.cell + c.cells);
    }
    pos
}

/// The cells of each wrapped row the char span `lo..hi` covers, the rows a
/// drag in the box reverses: the ends cut, the rows between whole.
fn prompt_span(map: &PromptMap, lo: usize, hi: usize) -> Vec<(usize, usize, usize)> {
    let (lo_row, lo_cell) = prompt_pos(map, lo);
    let (hi_row, hi_cell) = prompt_pos(map, hi);
    let mut widths: Vec<usize> = Vec::new();
    for c in &map.chars {
        if c.row == widths.len() {
            widths.push(0);
        }
        widths[c.row] = c.cell + c.cells;
    }
    let mut out = Vec::new();
    for row in lo_row..=hi_row {
        let from = if row == lo_row { lo_cell } else { 0 };
        let to = if row == hi_row {
            hi_cell
        } else {
            widths.get(row).copied().unwrap_or(0)
        };
        if from < to {
            out.push((row, from, to));
        }
    }
    out
}

/// The chars a click in the prompt box takes: the word under it, or its line
/// when the click came a third time. `None` where they cover no char.
fn prompt_word_span(buf: &str, at: usize, line_wide: bool) -> Option<(usize, usize)> {
    let chars: Vec<char> = buf.chars().collect();
    if chars.is_empty() {
        return None;
    }
    let at = at.min(chars.len());
    let (lo, hi) = if line_wide {
        let lo = chars[..at]
            .iter()
            .rposition(|&c| c == '\n')
            .map_or(0, |i| i + 1);
        let hi = chars[at..]
            .iter()
            .position(|&c| c == '\n')
            .map_or(chars.len(), |i| at + i);
        (lo, hi)
    } else {
        token_span(buf, at)
    };
    (lo < hi).then_some((lo, hi))
}

/// The columns a click on a transcript row takes: the word under the cell, or
/// the row's line when the click came a third time. `None` where the span
/// covers no char of the row.
fn word_cols(line: &Line<'static>, col: usize, line_wide: bool) -> Option<(usize, usize)> {
    let mut starts = Vec::new();
    let mut text = String::new();
    let mut at = 0usize;
    for span in &line.spans {
        for c in span.content.chars() {
            starts.push(at);
            at += c.width().unwrap_or(1).max(1);
            text.push(c);
        }
    }
    if text.is_empty() {
        return None;
    }
    let (lo, hi) = if line_wide {
        (0, text.trim_end().chars().count())
    } else {
        // The char the cell covers; a cell past the row's end is its last one.
        let i = starts
            .iter()
            .position(|&s| s > col)
            .map_or(starts.len(), |i| i);
        token_span(&text, i.saturating_sub(1))
    };
    (lo < hi).then(|| (starts[lo], starts[hi - 1]))
}

/// The chars from the start of the whitespace-delimited token the cursor is in
/// or next to, to its end.
fn token_span(line: &str, cursor: usize) -> (usize, usize) {
    let chars: Vec<char> = line.chars().collect();
    let at = cursor.min(chars.len());
    let mut start = at;
    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }
    let mut end = at;
    while end < chars.len() && !chars[end].is_whitespace() {
        end += 1;
    }
    (start, end)
}

/// How the one row the status and the info share is split, in cells.
fn shared_row(status: &str, parts: &[(Info, String)], cols: usize) -> (usize, usize) {
    let status_want = status.width();
    let info_want = info_text(parts).width();
    if info_want == 0 {
        return (status_want, 0);
    }
    let gap = usize::from(status_want > 0);
    if status_want + gap + info_want <= cols {
        return (status_want, info_want);
    }
    let status_cols = status_want.min(cols / 2);
    let info_cols = cols.saturating_sub(status_cols + usize::from(status_cols > 0));
    (status_cols, info_cols)
}

/// The row's left end: the directory, dim, then the session's name, cut to
/// `width` cells.
fn left_line(dir: Option<&str>, tail: &str, width: usize) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    if let Some(dir) = dir {
        let text = clip(dir, width);
        used += text.width();
        spans.push(Span::styled(text, DIM));
        if used + SEP.width() < width && !tail.is_empty() {
            spans.push(Span::styled(SEP, DIM));
            used += SEP.width();
        }
    }
    let text = clip(tail, width.saturating_sub(used));
    if !text.is_empty() {
        spans.push(Span::raw(text));
    }
    Line::from(spans)
}

/// The info row as styled pieces joined by `SEP`, cut to `width` cells.
fn info_line(parts: &[(Info, String)], width: usize) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for (kind, text) in parts {
        if !spans.is_empty() {
            if used + SEP.width() >= width {
                break;
            }
            spans.push(Span::styled(SEP, DIM));
            used += SEP.width();
        }
        let text = clip(text, width - used);
        used += text.width();
        spans.push(Span::styled(text, kind.style()));
    }
    Line::from(spans)
}

/// A row with nothing on it. Blocks do not begin or end with one.
fn blank(line: &Line<'static>) -> bool {
    line.spans.iter().all(|span| span.content.trim().is_empty())
}

/// The characters of a row whose cells fall inside the columns `from..=to`, as
/// one string: what a mouse drag took out of it.
fn slice_cols(line: &Line<'static>, from: usize, to: usize) -> String {
    let mut out = String::new();
    let mut col = 0usize;
    for span in &line.spans {
        for c in span.content.chars() {
            let width = c.width().unwrap_or(1).max(1);
            if col + width > from && col <= to {
                out.push(c);
            }
            col += width;
        }
    }
    out
}

/// The same row with the cells inside the columns `from..=to` reversed: the
/// highlight a selection draws.
fn reverse_cols(line: &Line<'static>, from: usize, to: usize) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut col = 0usize;
    for span in &line.spans {
        let mut text = String::new();
        let mut on: Option<bool> = None;
        for c in span.content.chars() {
            let width = c.width().unwrap_or(1).max(1);
            let selected = col + width > from && col <= to;
            if let Some(was) = on.filter(|&was| was != selected) {
                spans.push(Span::styled(
                    std::mem::take(&mut text),
                    reversed(span.style, was),
                ));
            }
            on = Some(selected);
            text.push(c);
            col += width;
        }
        if let Some(selected) = on {
            spans.push(Span::styled(text, reversed(span.style, selected)));
        }
    }
    let mut out = line.clone();
    out.spans = spans;
    out
}

/// A span's style, reversed when a selection covers it.
fn reversed(style: Style, on: bool) -> Style {
    if on {
        style.add_modifier(Modifier::REVERSED)
    } else {
        style
    }
}

/// A row's tabs as the spaces a terminal would put there: to the next stop of
/// eight cells from the start of the row.
fn expand_tabs(line: Line<'static>) -> Line<'static> {
    if !line.spans.iter().any(|span| span.content.contains('\t')) {
        return line;
    }
    let mut column = 0;
    let spans = line
        .spans
        .into_iter()
        .map(|span| {
            let mut text = String::with_capacity(span.content.len());
            for c in span.content.chars() {
                if c == '\t' {
                    let pad = TAB - column % TAB;
                    text.extend(std::iter::repeat_n(' ', pad));
                    column += pad;
                } else {
                    text.push(c);
                    column += c.width().unwrap_or(0);
                }
            }
            Span::styled(text, span.style)
        })
        .collect::<Vec<_>>();
    Line { spans, ..line }
}

/// Break a styled line into display rows of at most `width` cells, each row
/// after the first indented by `hang`. Styles are carried across the break, so
/// a wrapped echo keeps its color.
fn wrap(line: Line<'static>, width: usize, hang: usize) -> Vec<Line<'static>> {
    // A field too narrow for the indent and a cell of text wraps flush.
    let hang = if hang < width { hang } else { 0 };
    let mut rows: Vec<Line<'static>> = Vec::new();
    let mut row: Vec<Span<'static>> = Vec::new();
    let mut col = 0usize;
    // A style set on the line does not reach its spans: `Line::styled` keeps it
    // on the line, and the rows built here are new, so patch it in per span.
    let base = line.style;
    for span in line.spans {
        let style = base.patch(span.style);
        let mut text = String::new();
        for piece in crate::text::clusters(&span.content) {
            let cells = crate::text::width(piece);
            if col > 0 && col + cells > width {
                if !text.is_empty() {
                    row.push(Span::styled(std::mem::take(&mut text), style));
                }
                rows.push(Line::from(std::mem::take(&mut row)));
                if hang > 0 {
                    row.push(Span::raw(" ".repeat(hang)));
                }
                col = hang;
            }
            text.push_str(piece);
            col += cells;
        }
        if !text.is_empty() {
            row.push(Span::styled(text, style));
        }
    }
    rows.push(Line::from(row));
    rows
}

/// Text to transcript lines. A newline ends a line, so text that starts with
/// one starts with a blank line — which is exactly what a separator is. The
/// last one only closes the final line, so it must not add an empty one.
pub(crate) fn split(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    lines
}

// ---- without a tty ----

/// Read one line with cooked input. Used when stdin or stdout is not a tty:
/// there is no terminal to own, so the kernel does the editing.
#[allow(clippy::disallowed_methods)] // the one reader of a piped run's lines
pub fn cooked_line() -> Option<String> {
    line_from(&mut io::stdin().lock())
}

/// One line from `input`, without its line ending; `None` at the end. Taken
/// apart from stdin so a test never reads the terminal it runs in.
fn line_from(input: &mut impl io::BufRead) -> Option<String> {
    let mut line = String::new();
    if input.read_line(&mut line).ok()? == 0 {
        return None;
    }
    Some(line.trim_end_matches(['\n', '\r']).to_string())
}

/// True when the screen can own the terminal.
#[allow(clippy::disallowed_methods)] // asks, writes nothing
pub fn is_interactive() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// The screen's own handle on stdout: while a `Screen` exists it is the only
/// writer, and this is where it gets the stream.
#[allow(clippy::disallowed_methods)] // the screen's backend
fn backend() -> (CrosstermBackend<Held>, Held) {
    let held = Held::new();
    (CrosstermBackend::new(held.clone()), held)
}

#[allow(clippy::disallowed_methods)] // the screen's backend
fn write_stdout(bytes: &[u8]) -> io::Result<()> {
    let mut out = io::stdout();
    out.write_all(bytes)?;
    out.flush()
}

/// Give the terminal back from outside the screen's own loop: a signal ends
/// the process without running `close`, and a terminal left in the alternate
/// screen with the mouse still reporting is the shell's next problem. Nothing
/// to do while no screen is up — a piped run's stdout is the model's text.
pub fn restore_terminal() {
    if !crate::text::screen_is_up() {
        return;
    }
    let _ = write_stdout(MOUSE_OFF.as_bytes());
    ratatui::restore();
}

/// Stdout that holds a paint until it ends. ratatui's backend flushes after
/// every cursor move and clear, and a terminal that renders between two of
/// those writes shows the frame erased; while a paint is open a flush keeps the
/// bytes, and the flush that closes it sends them as one write.
#[derive(Clone)]
struct Held(Rc<RefCell<Sheet>>);

struct Sheet {
    open: bool,
    bytes: Vec<u8>,
    /// Stdout's descriptor, not `Stdout`: that one is line-buffered, and writes
    /// a frame with a newline in it as two.
    out: Option<File>,
}

impl Held {
    #[allow(clippy::disallowed_methods)] // the screen's backend
    fn new() -> Held {
        use std::os::fd::AsFd;
        let out = io::stdout()
            .as_fd()
            .try_clone_to_owned()
            .ok()
            .map(File::from);
        Held(Rc::new(RefCell::new(Sheet {
            open: false,
            bytes: Vec::new(),
            out,
        })))
    }

    /// Open or close the paint, returning whether it was open.
    fn hold(&self, open: bool) -> bool {
        std::mem::replace(&mut self.0.borrow_mut().open, open)
    }
}

impl Write for Held {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut paint = self.0.borrow_mut();
        if paint.open || paint.bytes.is_empty() {
            return Ok(());
        }
        let Sheet { bytes, out, .. } = &mut *paint;
        match out {
            Some(out) => out.write_all(bytes)?,
            // No descriptor to copy: stdout, in as many writes as it takes.
            None => write_stdout(bytes)?,
        }
        bytes.clear();
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    /// A stand-in slash menu for the screen's own tests: the old flat list,
    /// fuzzily matched, so these tests exercise the frame and the keys rather
    /// than the command grammar (`slash.rs` owns that).
    fn set_commands(screen: &mut Screen, commands: Vec<String>) {
        screen.set_slash_completer(move |line, _| {
            let mut found: Vec<String> = match line.split_once(' ') {
                None => commands
                    .iter()
                    .filter(|c| !c.contains(' ') && fuzzily(line, c))
                    .cloned()
                    .collect(),
                Some((_, arg)) if !arg.contains(char::is_whitespace) => commands
                    .iter()
                    .filter(|c| fuzzily(line, c))
                    .cloned()
                    .collect(),
                Some(_) => Vec::new(),
            };
            found.sort_by_key(|c| !c.starts_with(line));
            found
        });
    }

    fn fuzzily(pattern: &str, line: &str) -> bool {
        let mut rest = line.chars();
        pattern.chars().all(|want| rest.any(|have| have == want))
    }

    /// The cursor goes where the character at it is drawn, not where the row
    /// it was on ended.
    #[test]
    fn the_cursor_sits_where_the_character_at_it_is_drawn() {
        // Width 4: "abcd" fills a row, "e" starts the next.
        let (rows, (row, col)) = prompt_layout("abcde", 4, 4);
        assert_eq!(rows, vec!["abcd", "e"]);
        assert_eq!((row, col), (1, 0), "the first cell of the wrapped row");
        // The cursor on a newline closes the row it is on.
        let (rows, (row, col)) = prompt_layout("ab\ncd", 2, 10);
        assert_eq!(rows, vec!["ab", "cd"]);
        assert_eq!((row, col), (0, 2));
        // The end of the buffer at a full row is already the next row.
        let (rows, (row, col)) = prompt_layout("abcd", 4, 4);
        assert_eq!(rows, vec!["abcd", ""]);
        assert_eq!((row, col), (1, 0));
    }

    #[test]
    fn a_frame_never_takes_the_whole_screen() {
        for height in 3u16..=12 {
            let mut screen = Screen::test_screen(30, height);
            screen.set_queued(&["one".to_string(), "two".to_string()]);
            screen.insert_text("abc");
            screen.draw().unwrap();
            let rows = screen.frame_height();
            assert!(rows < height, "height {height}: the frame took every row");
            let frame = screen.frame();
            assert!(frame.prompt.y >= 1, "height {height}");
        }
    }

    #[test]
    fn a_short_frame_keeps_its_parts_apart_and_its_first_row_blank() {
        // The queue alone still gets the frame's blank first row.
        let mut screen = Screen::test_screen(40, 12);
        screen.set_queued(&["one".to_string()]);
        screen.draw().unwrap();
        let frame = screen.frame();
        assert_eq!(
            frame.queued.y,
            screen.frame_top() + 1,
            "the queue takes the row under the first"
        );
        // A terminal too short for the frame the prompt asks for: the box is
        // cropped to the rows the layout gave it, the status keeps its rows
        // only when they exist, and neither carries part of the other.
        // One row cannot hold the frame's blank first row and a prompt row, so
        // the loop starts at two.
        for height in 2u16..=6 {
            let mut screen = Screen::test_screen(40, height);
            screen.insert_text("abc");
            screen.draw().unwrap();
            let frame = screen.frame();
            // The status needs the full box and the frame's own rows: a
            // shorter terminal gives the status up to keep the box's text.
            assert_eq!(
                frame.status.height > 0,
                height >= 8,
                "height {height}: status {:?}",
                frame.status
            );
            if frame.status.height == 0 {
                assert!(
                    frame.prompt.y + frame.prompt.height <= height,
                    "height {height}: prompt {:?}",
                    frame.prompt
                );
                continue;
            }
            assert!(
                frame.prompt.y + frame.prompt.height <= frame.status.y,
                "height {height}: prompt {:?} status {:?}",
                frame.prompt,
                frame.status
            );
            let row: String = (0..40)
                .map(|x| {
                    screen.test_buffer()[(x, frame.status.y)]
                        .symbol()
                        .to_string()
                })
                .collect();
            assert!(
                !row.contains('┌') && !row.contains('└') && !row.contains('│'),
                "height {height}: {row:?}"
            );
        }
    }

    #[test]
    fn a_squeezed_queue_paints_nothing_on_the_transcript() {
        let mut screen = Screen::test_screen(60, 12);
        screen.output("above\n");
        screen.insert_text("a\nb\nc\nd\ne");
        screen.set_queued(&["waiting".to_string()]);
        screen.draw().unwrap();
        let row = |screen: &Screen, y: u16| -> String {
            (0..60)
                .map(|x| screen.test_buffer()[(x, y)].symbol().to_string())
                .collect()
        };
        assert!(row(&screen, 0).contains("above"), "{:?}", row(&screen, 0));
        assert!(!row(&screen, 0).contains("↑ to edit"));
        let frame = screen.frame();
        assert!(
            frame.prompt.y + frame.prompt.height < frame.status.y,
            "the blank row between the box and the status is gone: {:?} {:?}",
            frame.prompt,
            frame.status
        );
    }

    #[test]
    fn a_short_terminal_draws_the_prompt_plain_when_the_box_cannot_fit() {
        // Three rows: no room for a border row above and below the text, so
        // the prompt is one plain row carrying what was typed.
        let mut screen = Screen::test_screen(40, 3);
        screen.insert_text("abc");
        screen.draw().unwrap();
        let frame = screen.frame();
        assert_eq!(frame.prompt.height, 1);
        let text: String = screen
            .test_buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("abc"), "{text}");
        assert!(!text.contains('┌'), "{text}");

        // Six rows: the status gives way and the box keeps its three rows.
        let mut screen = Screen::test_screen(40, 6);
        screen.insert_text("abc");
        screen.draw().unwrap();
        let frame = screen.frame();
        assert_eq!(frame.prompt.height, 3);
        assert_eq!(frame.status.height, 0);
        let text: String = screen
            .test_buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("abc"), "{text}");
    }

    #[test]
    fn a_chooser_takes_its_filter_without_committing_it() {
        let mut screen = Screen::test_screen(40, 12);
        screen.set_menu("Pick", vec!["one".into()], false);
        screen.insert_text("deep");
        let query = screen.take_query();
        assert_eq!(query, "deep");
        assert!(screen.rows.is_empty(), "a query leaves no transcript block");
        assert!(screen.recall.history.is_empty(), "nor a history step");
        assert!(screen.ed.buf.is_empty());
        // A chooser too short to draw its rows is still a chooser: the keys
        // that pick a row must work, and no candidate hint takes its place.
        let mut screen = Screen::test_screen(40, 8);
        screen.set_menu("Pick", vec!["one".into()], false);
        screen.draw().unwrap();
        assert!(screen.menu_active());
        let frame = screen.frame();
        assert_eq!(frame.list.height, 0);
    }

    #[test]
    fn a_block_starting_with_a_blank_row_still_gets_one_blank() {
        let mut screen = Screen::test_screen(40, 12);
        screen.output("first\n");
        screen.output("\nhi\n");
        screen.draw().unwrap();
        let rows: Vec<String> = screen
            .test_buffer()
            .content
            .chunks(40)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        let top = screen.frame_top() as usize;
        let last = rows[..top]
            .iter()
            .rposition(|row| !row.trim().is_empty())
            .unwrap();
        assert!(rows[last].contains("hi"), "{:?}", rows[..top].to_vec());
        // The row above the block is the one blank separator, not two.
        assert!(rows[last - 1].trim().is_empty());
        assert!(
            !rows[last - 2].trim().is_empty(),
            "{:?}",
            rows[..top].to_vec()
        );
    }

    #[test]
    fn clip_counts_cells_not_chars() {
        assert_eq!(clip("日本語", 4), "日…");
        assert_eq!(clip("abcd", 4), "abcd");
    }

    /// A frame field is one row of terminal: no escape, no bell, no bidi.
    #[test]
    fn a_frame_field_carries_no_terminal_sequence() {
        assert_eq!(clip("a\x1b[7mb", 10), "a[7mb");
        assert_eq!(clip("a\u{202e}b", 10), "ab");
        assert_eq!(clip("\x1b]52;c;ZWNobyBoaQ==\x07", 40), "]52;c;ZWNobyBoaQ==");
        assert_eq!(clip("x\ny", 10), "xy");
    }

    /// The transcript is a terminal too: a model's prose, a command's output
    /// and a title are symbols in cells, written as they stand.
    #[test]
    fn a_transcript_row_carries_no_terminal_sequence() {
        let mut screen = Screen::test_screen(40, 10);
        screen.output("escape \x1b[7mhere\x07\n");
        screen.insert(vec![Line::from("call \x1b]0;title\x07")], Block::Tool);
        let rows = screen.transcript();
        assert!(rows.iter().any(|row| row.contains("escape")), "{rows:?}");
        assert!(
            rows.iter()
                .all(|row| !row.contains('\x1b') && !row.contains('\x07')),
            "{rows:?}"
        );
    }

    #[test]
    fn split_drops_only_the_final_newline() {
        assert_eq!(split("a\nb\n"), vec!["a", "b"]);
        assert_eq!(split("a\n\nb"), vec!["a", "", "b"]);
        // No text is no line, so nothing ends the block being collected.
        assert_eq!(split(""), Vec::<&str>::new());
    }

    #[test]
    fn prompt_layout_wraps_and_tracks_cursor() {
        let (rows, (row, col)) = prompt_layout("ab\ncd", 5, 10);
        assert_eq!(rows, vec!["ab", "cd"]);
        assert_eq!((row, col), (1, 2));
        // A row filled to its last cell breaks the cursor onto the next one.
        let (rows, (row, col)) = prompt_layout("abcdefgh", 8, 8);
        assert_eq!(rows, vec!["abcdefgh", ""]);
        assert_eq!((row, col), (1, 0));
    }

    /// The allocation-free count and the windowed rows agree with the full
    /// layout: a long paste lays out only the rows a frame can show.
    #[test]
    fn the_prompt_extent_and_window_agree_with_the_whole_layout() {
        let cases: Vec<(String, usize)> = vec![
            (String::new(), 0),
            ("abcd\nef".into(), 2),
            ("abcde".into(), 5),
            ("a\tb 日本語 \u{1}c".into(), 3),
            ("x\n\n\ny".into(), 4),
            ("ゆ".repeat(30), 5),
        ];
        for (buf, cursor) in &cases {
            let (buf, cursor) = (buf.as_str(), *cursor);
            for width in [1usize, 3, 8, 20] {
                let (rows, (row, col)) = prompt_layout(buf, cursor, width);
                let (total, crow, ccol) = prompt_extent(buf, cursor, width);
                assert_eq!(total, rows.len(), "{buf:?} at {width}");
                assert_eq!((crow as u16, ccol as u16), (row, col), "{buf:?}");
                assert_eq!(prompt_window(buf, width, 0, total), rows);
                for (first, count) in [(0usize, 1usize), (1, 2), (total / 2, 2)] {
                    let window = prompt_window(buf, width, first, count);
                    assert_eq!(window.len(), count);
                    let end = (first + count).min(total);
                    assert_eq!(window[..end - first], rows[first..end]);
                }
            }
        }
    }

    #[test]
    fn a_tab_in_the_box_reaches_the_next_stop() {
        let (rows, (row, col)) = prompt_layout("a\tb", 2, 20);
        assert_eq!(rows, vec!["a       b"]);
        assert_eq!((row, col), (0, 8));
        // Eight cells at the limit wraps with no cell lost.
        let (rows, _) = prompt_layout("a\tb", 0, 8);
        assert_eq!(rows, vec!["a       ", "b"]);
        // The box and the map place the same cells.
        let map = prompt_map("a\tb", 8);
        let mut by_row = vec![String::new(); 2];
        for c in &map.chars {
            let ch = "a\tb".chars().nth(c.index).unwrap();
            if ch == '\t' {
                by_row[c.row].extend(std::iter::repeat_n(' ', c.cells));
            } else {
                by_row[c.row].push(ch);
            }
        }
        assert_eq!(by_row, rows);
    }

    #[test]
    fn a_leading_slash_line_completes_as_a_path_when_no_command_matches() {
        let mut screen = Screen::test_screen(40, 10);
        screen.set_slash_completer(|_, _| Vec::new());
        screen.set_completer(|_, _| vec!["/usr/lib/".to_string()]);
        screen.insert_text("/usr");
        assert_eq!(screen.candidates(), vec!["/usr/lib/".to_string()]);
        // A command that does match keeps the command list.
        screen.set_slash_completer(|_, _| vec!["/mcp".to_string()]);
        screen.ed.buf = "/mc".into();
        assert_eq!(screen.candidates(), vec!["/mcp".to_string()]);
    }

    #[test]
    fn an_invisible_mark_is_dropped_from_a_row_not_drawn_as_a_space() {
        let mut screen = Screen::test_screen(40, 10);
        screen.output("a\u{202e}b\n");
        screen.draw().unwrap();
        let text: String = screen
            .test_buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("ab"), "{text:?}");
        assert!(!text.contains("a b"), "{text:?}");
    }

    #[test]
    fn a_user_line_is_echoed_as_typed() {
        let mut screen = Screen::test_screen(60, 12);
        screen.echo_user("a *b* `code` # heading **bold**");
        let rows = screen.transcript();
        assert!(
            rows.iter()
                .any(|row| row.contains("a *b* `code` # heading **bold**")),
            "{rows:?}"
        );
    }

    #[test]
    fn prompt_layout_draws_controls_as_one_cell() {
        let (rows, (row, col)) = prompt_layout("a\u{1}b", 3, 20);
        assert_eq!(rows, vec!["a b"]);
        assert_eq!((row, col), (0, 3));
    }

    #[test]
    fn wrap_breaks_at_cells() {
        let rows = wrap(Line::from("hello world"), 6, 0);
        let text: Vec<String> = rows
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(text, vec!["hello ", "world"]);
    }

    /// A tool row that wraps keeps its text's column, so a long script line
    /// does not spill to the left of the command it belongs to.
    #[test]
    fn wrap_hangs_a_tool_row_under_its_text() {
        let rows = wrap(Line::from("  ▷ abcdefgh"), 8, 4);
        let text: Vec<String> = rows
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(text, vec!["  ▷ abcd", "    efgh"]);
    }

    #[test]
    fn a_paint_holds_its_writes_until_the_synchronized_update_closes() {
        let dir = crate::state::testenv::dir("ui-held");
        let path = dir.join("out");
        let out = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let held = Held(Rc::new(RefCell::new(Sheet {
            open: false,
            bytes: Vec::new(),
            out: Some(out),
        })));
        let mut writer = Held(Rc::clone(&held.0));
        // Inside the hold a flush is a no-op: nothing leaves until the paint
        // closes, so a terminal never sees an erased frame.
        assert!(!writer.hold(true));
        writer.write_all(b"one").unwrap();
        writer.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        assert!(writer.hold(false));
        writer.write_all(b"two").unwrap();
        writer.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"onetwo");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repaint_paints_only_what_changed() {
        let mut screen = Screen::test_screen(40, 10);
        screen.draw().unwrap();
        // A frame is out: nothing is pending until a setter runs.
        assert!(!screen.is_dirty());
        screen.set_info([(Info::Selection, "after".to_string())]);
        assert!(screen.is_dirty());
        screen.repaint();
        assert!(!screen.is_dirty());
        let text: String = screen
            .test_buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("after"), "{text}");
        // A transcript line marks the screen dirty and no more: the loop
        // paints, and a write that finished off the UI thread cannot strand
        // the row.
        screen.output("plain text\n");
        assert!(screen.is_dirty());
        screen.repaint();
        assert!(!screen.is_dirty());
    }

    #[test]
    fn live_region_renders_prompt_status_info_and_queue() {
        let mut screen = Screen::test_screen(40, 14);
        screen.ed.buf = "hi".into();
        screen.ed.cursor = 2;
        screen.set_status("Thinking…");
        screen.set_info([
            (Info::Selection, "p/m".to_string()),
            (Info::Level, "default".to_string()),
        ]);
        screen.set_queued(&["later".to_string()]);
        screen.draw().unwrap();
        let text: Vec<String> = screen
            .test_buffer()
            .content
            .chunks(40)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        let text = text.join("\n");
        assert!(text.contains("│ hi "), "{text}");
        // The box around the line is the prompt's cyan, one cell in from the
        // edge; the text inside it keeps the theme's own foreground and
        // background, one cell in from the line.
        let row = screen.frame().prompt.y + 1;
        let cell = |x: u16| screen.test_buffer()[(x, row)].clone();
        assert_eq!((cell(1).symbol(), cell(1).fg), ("│", Color::Cyan));
        assert_eq!(cell(2).symbol(), " ");
        assert_eq!(cell(3).symbol(), "h");
        assert_eq!((cell(3).fg, cell(3).bg), (Color::Reset, Color::Reset));
        assert_eq!(cell(38).symbol(), "│");
        assert_eq!(cell(38).fg, Color::Cyan);
        assert_eq!(cell(0).symbol(), " ");
        assert!(text.contains("Thinking…"), "{text}");
        assert!(text.contains("p/m  ·  default"), "{text}");
        assert!(text.contains("Queued: later"), "{text}");
        // The queued line keeps a blank row above it: a message waiting for the
        // boundary is not the transcript's last line.
        let row = screen.frame().queued.y;
        let above: String = (0..40)
            .map(|x| screen.test_buffer()[(x, row)].symbol().to_string())
            .collect();
        assert_eq!(above.trim(), "", "{above:?}");
        let label: String = (0..40)
            .map(|x| screen.test_buffer()[(x, row + 1)].symbol().to_string())
            .collect();
        assert!(label.contains("Queued: later"), "{label:?}");
    }

    #[test]
    fn the_pending_row_sits_above_the_queue_a_blank_row_apart() {
        let mut screen = Screen::test_screen(40, 14);
        screen.set_status("Responding");
        screen.set_queued(&["one".to_string()]);
        screen.draw().unwrap();
        let frame = screen.frame();
        assert_eq!(frame.pending.height, 1);
        let row = |screen: &Screen, y: u16| -> String {
            (0..40)
                .map(|x| screen.test_buffer()[(x, y)].symbol().to_string())
                .collect()
        };
        // The frame's first row is the blank that keeps it off the transcript.
        assert_eq!(row(&screen, frame.pending.y - 1).trim(), "");
        let pending = row(&screen, frame.pending.y);
        let glyph = pending.trim_start().chars().next().unwrap();
        assert!(SPINNER.contains(&glyph), "{pending:?}");
        assert!(pending.contains("Responding"), "{pending:?}");
        // One blank row, then the queued line.
        assert_eq!(row(&screen, frame.pending.y + 1).trim(), "");
        assert!(row(&screen, frame.pending.y + 2).contains("Queued: one"));
    }

    #[test]
    fn the_queue_beats_the_pending_row_for_the_last_rows() {
        // Twelve rows while a turn runs: the pending row gives way so the
        // line the user just queued stays on screen.
        let mut screen = Screen::test_screen(40, 12);
        screen.set_status("Responding");
        screen.set_queued(&["hello".to_string()]);
        screen.draw().unwrap();
        let frame = screen.frame();
        assert_eq!(frame.pending.height, 0, "{:?}", frame.pending);
        assert_eq!(frame.queued.height, 3);
        let row = |screen: &Screen, y: u16| -> String {
            (0..40)
                .map(|x| screen.test_buffer()[(x, y)].symbol().to_string())
                .collect()
        };
        assert!(row(&screen, frame.queued.y + 1).contains("Queued: hello"));
        assert!(row(&screen, frame.queued.y + 2).contains("↑ to edit"));
    }

    #[test]
    fn a_pending_row_the_layout_dropped_does_not_spin() {
        // Eight rows: no room for the pending row, so the status still paints
        // nowhere and the clock must not mark the screen dirty for it.
        let mut screen = Screen::test_screen(40, 8);
        screen.set_status("Thinking…");
        screen.set_name("t");
        screen.draw().unwrap();
        assert_eq!(screen.frame().pending.height, 0);
        screen.repaint();
        assert!(!screen.is_dirty());
        screen.spin_epoch = Instant::now() - std::time::Duration::from_millis(150);
        screen.repaint();
        assert!(!screen.is_dirty(), "a hidden spinner painted");
        // The status row still carries the name.
        let frame = screen.frame();
        let text: String = (0..40)
            .map(|x| {
                screen.test_buffer()[(x, frame.status.y)]
                    .symbol()
                    .to_string()
            })
            .collect();
        assert!(text.trim().starts_with('t'), "{text:?}");
    }

    #[test]
    fn the_spinner_turns_on_the_clock_not_on_the_paint() {
        let mut screen = Screen::test_screen(40, 14);
        screen.set_status("Thinking…");
        screen.draw().unwrap();
        let glyph = |screen: &mut Screen| {
            let frame = screen.frame();
            screen.test_buffer()[(1, frame.pending.y)]
                .symbol()
                .to_string()
        };
        screen.repaint();
        let first = glyph(&mut screen);
        // The same instant is the same frame: no repaint.
        screen.repaint();
        assert!(!screen.is_dirty());
        assert_eq!(glyph(&mut screen), first);
        // A hundred milliseconds on, the glyph has turned and the screen is
        // marked to paint it.
        screen.spin_epoch = Instant::now() - std::time::Duration::from_millis(150);
        screen.repaint();
        let turned = glyph(&mut screen);
        assert_ne!(turned, first);
        assert_eq!(turned, SPINNER[1].to_string());
    }

    #[test]
    fn the_queue_stacks_one_row_a_line_and_up_takes_it_back() {
        let mut screen = Screen::test_screen(40, 16);
        screen.set_history(vec!["older".to_string()]);
        screen.set_queued(&["one".to_string(), "two".to_string()]);
        screen.draw().unwrap();
        let frame = screen.frame();
        let row = |screen: &Screen, y: u16| -> String {
            (0..40)
                .map(|x| screen.test_buffer()[(x, y)].symbol().to_string())
                .collect()
        };
        // Oldest first, under the blank row, with the hint under them all.
        assert_eq!(row(&screen, frame.queued.y).trim(), "");
        assert!(row(&screen, frame.queued.y + 1).contains("Queued: one"));
        assert!(row(&screen, frame.queued.y + 2).contains("Queued: two"));
        assert!(row(&screen, frame.queued.y + 3).contains("↑ to edit"));
        // Up is the queue while lines wait, and the history once they are gone.
        assert!(matches!(
            press(&mut screen, KeyCode::Up, KeyModifiers::NONE),
            Action::Recall
        ));
        screen.set_queued(&[]);
        press(&mut screen, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "older");
    }

    #[test]
    fn a_queue_taller_than_the_screen_keeps_the_newest_lines_and_the_hint() {
        // Twelve rows: one is the transcript's, the status keeps its three,
        // and the queue takes the rest.
        let mut screen = Screen::test_screen(40, 12);
        let lines: Vec<String> = (1..=6).map(|n| format!("m{n}")).collect();
        screen.set_queued(&lines);
        screen.draw().unwrap();
        let frame = screen.frame();
        let row = |screen: &Screen, y: u16| -> String {
            (0..40)
                .map(|x| screen.test_buffer()[(x, y)].symbol().to_string())
                .collect()
        };
        // Blank, the newest line, the hint: the row that says how to get the
        // rest back is the last one to give way.
        assert_eq!(frame.queued.height, 3);
        assert!(row(&screen, frame.queued.y + 1).contains("Queued: m6"));
        assert!(row(&screen, frame.queued.y + 2).contains("↑ to edit"));
    }

    #[test]
    fn explore_mode_colors_the_box_not_the_selection_row() {
        let mut screen = Screen::test_screen(40, 10);
        screen.set_explore(true);
        screen.set_info([(Info::Selection, "p/m".to_string())]);
        screen.draw().unwrap();
        // The outline says the tool set is read-only; what the session talks to
        // is still the prompt's cyan.
        let row = screen.frame().prompt.y + 1;
        let info_row = screen.frame().status.y;
        let cell = |x: u16, y: u16| screen.test_buffer()[(x, y)].clone();
        assert_eq!(
            (cell(1, row).symbol(), cell(1, row).fg),
            ("│", Color::Yellow)
        );
        assert_eq!(cell(38, row).fg, Color::Yellow);
        let x = (0..40)
            .find(|x| cell(*x, info_row).symbol() == "p")
            .expect("selection row");
        assert_eq!(cell(x, info_row).fg, Color::Cyan);
    }

    #[test]
    fn a_long_info_does_not_cut_the_pending_row() {
        let mut screen = Screen::test_screen(40, 12);
        screen.set_status("Responding after a long wait");
        screen.set_name("a long session title");
        screen.set_info([
            (Info::Selection, "mock/mock-1".to_string()),
            (Info::Level, "default".to_string()),
            (Info::Fill(Some(13)), "1125/8192 (13%)".to_string()),
        ]);
        screen.draw().unwrap();
        let frame = screen.frame();
        let row = |screen: &Screen, y: u16| -> String {
            (0..40)
                .map(|x| screen.test_buffer()[(x, y)].symbol().to_string())
                .collect()
        };
        // The pending row has the whole width, whatever the info asks for:
        // only the screen edge clips the harness's own activity.
        let pending = row(&screen, frame.pending.y);
        assert!(
            pending.contains("Responding after a long wait"),
            "{pending:?}"
        );
        let glyph = pending.trim_start().chars().next().unwrap();
        assert!(SPINNER.contains(&glyph), "{pending:?}");
        assert_eq!(
            screen.test_buffer()[(1, frame.pending.y)].fg,
            Color::Magenta,
            "{pending:?}"
        );
        // The name and the info share the row under the prompt, each half.
        let status = row(&screen, frame.status.y);
        assert!(status.contains("a long session tit"), "{status:?}");
        assert!(status.contains("mock/mock-1"), "{status:?}");
    }

    #[test]
    fn a_row_with_room_does_not_cut_the_info() {
        // The info takes what the name leaves: only the row itself bounds it,
        // so a window wide enough for both shows every piece whole.
        let mut screen = Screen::test_screen(120, 10);
        screen.set_name("a long session title");
        screen.set_status("Thinking…");
        screen.set_info([
            (Info::Selection, "mock/mock-1".to_string()),
            (Info::Level, "default".to_string()),
            (Info::Fill(Some(3)), "34k/1.0M (3%)".to_string()),
        ]);
        screen.draw().unwrap();
        let text: String = screen
            .test_buffer()
            .content
            .chunks(120)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Thinking…"), "{text}");
        assert!(text.contains("a long session title"), "{text}");
        assert!(text.contains("34k/1.0M (3%)"), "{text}");
    }

    /// The cache rides behind the window it measures, so a narrow row gives up
    /// the rate first and then the mode, each whole rather than as a clipped
    /// tail.
    #[test]
    fn a_narrow_row_drops_the_rate_then_the_mode_behind_the_window() {
        let row = |width: u16| {
            let mut screen = Screen::test_screen(width, 10);
            screen.set_info([
                (Info::Selection, "mock/mock-1".to_string()),
                (Info::Fill(Some(3)), "34k/1.0M (3%)".to_string()),
                (Info::Cache, "900 cached".to_string()),
                (Info::Mode, "read-only".to_string()),
                (Info::Speed, "42 t/s".to_string()),
            ]);
            screen.draw().unwrap();
            let y = screen.frame().status.y;
            (0..width)
                .map(|x| screen.test_buffer()[(x, y)].symbol().to_string())
                .collect::<String>()
        };
        // Wide enough: every piece, the rate last and whole.
        let wide = row(72);
        assert!(wide.contains("900 cached"), "{wide:?}");
        assert!(wide.contains("42 t/s"), "{wide:?}");
        // Room for the window, the cache and the mode but not the rate: the
        // rate is what goes.
        let narrow = row(60);
        assert!(narrow.contains("34k/1.0M (3%)"), "{narrow:?}");
        assert!(narrow.contains("900 cached"), "{narrow:?}");
        assert!(narrow.contains("read-only"), "{narrow:?}");
        assert!(!narrow.contains("t/s"), "{narrow:?}");
        // Less room still: the mode goes after it, the window and the cache
        // staying.
        let shorter = row(48);
        assert!(shorter.contains("34k/1.0M (3%)"), "{shorter:?}");
        assert!(shorter.contains("900 cached"), "{shorter:?}");
        assert!(!shorter.contains("read-only"), "{shorter:?}");
        assert!(!shorter.contains("t/s"), "{shorter:?}");
    }

    #[test]
    fn every_info_piece_carries_its_own_color() {
        let mut screen = Screen::test_screen(100, 12);
        screen.set_name("zz");
        screen.set_info([
            (Info::Dir, "w".to_string()),
            (Info::Selection, "p/m".to_string()),
            (Info::Level, "high".to_string()),
            (Info::Fill(Some(93)), "93%".to_string()),
            (Info::Mode, "read-only".to_string()),
        ]);
        screen.draw().unwrap();
        let layout = screen.frame();
        let cells: Vec<(String, Color, Modifier)> = (0..100u16)
            .map(|x| {
                let cell = &screen.test_buffer()[(x, layout.status.y)];
                (cell.symbol().to_string(), cell.fg, cell.modifier)
            })
            .filter(|(symbol, ..)| symbol != " ")
            .collect();
        // Each piece carries one color of its own: the name is the terminal's
        // default, the selection the prompt's cyan, the level magenta, a nearly
        // full window red, a mode that cannot write yellow. The directory is
        // dim instead: it is context, not a thing the session is pointed at.
        let find = |first: &str| {
            cells
                .iter()
                .find(|(symbol, ..)| symbol == first)
                .unwrap_or_else(|| panic!("{first} is not on the row: {cells:?}"))
        };
        let color = |first: &str| find(first).1;
        assert_eq!(color("z"), Color::Reset);
        assert_eq!(color("w"), Color::Reset);
        assert!(find("w").2.contains(Modifier::DIM));
        assert_eq!(color("p"), Color::Cyan);
        assert_eq!(color("h"), Color::Magenta);
        assert_eq!(color("9"), Color::Red);
        assert_eq!(color("r"), Color::Yellow);
    }

    #[test]
    fn the_directory_leads_the_row_before_the_session_name() {
        let mut screen = Screen::test_screen(60, 10);
        screen.set_name("a title");
        screen.set_info([
            (Info::Dir, "~/w".to_string()),
            (Info::Selection, "p/m".to_string()),
        ]);
        screen.draw().unwrap();
        let y = screen.frame().status.y;
        let text: String = (0..60)
            .map(|x| screen.test_buffer()[(x, y)].symbol().to_string())
            .collect();
        // The directory is the row's first cell, the name behind it and the
        // pieces at the far end: the directory is no longer one of them.
        assert!(
            text.trim_start().starts_with(&format!("~/w{SEP}a title")),
            "{text:?}"
        );
        assert!(text.trim_end().ends_with("p/m"), "{text:?}");
    }

    #[test]
    fn the_prompt_sits_under_the_last_block() {
        let rows = |screen: &Screen| -> Vec<String> {
            screen
                .test_buffer()
                .content
                .chunks(40)
                .map(|row| row.iter().map(|cell| cell.symbol()).collect())
                .collect()
        };
        let mut screen = Screen::test_screen(40, 24);
        // An idle prompt keeps one row above it and no more: the seven it
        // needs are that blank row, the field with a row of padding on each
        // side of the text, a blank, the status and the row under that.
        screen.draw().unwrap();
        assert_eq!(screen.frame_height(), 7);
        screen.echo_user("a question");
        screen.output("an answer");
        screen.draw().unwrap();
        let frame = screen.frame();
        let text = rows(&screen);
        // The last block ends under a blank row, and the prompt is under that:
        // the separation is the frame's, so no block ends with one.
        assert_eq!(text[frame.prompt.y as usize - 2].trim_end(), " an answer");
        assert_eq!(text[frame.prompt.y as usize - 1].trim_end(), "");
        // An empty line is still a box: a line at the top and the bottom, and
        // the row it is typed on between them, all drawn in the prompt's cyan.
        let top = frame.prompt.y as usize;
        assert!(text[top].trim_end().starts_with(" ┌"), "{:?}", text[top]);
        assert!(
            text[top + 1].trim_end().starts_with(" │"),
            "{:?}",
            text[top + 1]
        );
        assert!(
            text[top + 2].trim_end().starts_with(" └"),
            "{:?}",
            text[top + 2]
        );
        assert!(
            !text[top + 1].chars().any(char::is_alphanumeric),
            "an empty box has no text in it: {:?}",
            text[top + 1]
        );
        for y in [frame.prompt.y, frame.prompt.y + 1, frame.prompt.y + 2] {
            let cell = &screen.test_buffer()[(1, y)];
            assert_eq!(cell.fg, Color::Cyan);
            assert_eq!(cell.bg, Color::Reset);
        }
        // A wrapped prompt grows into the frame's own top, and the rows it
        // asks for are the rows it uses; the blank row above it stays.
        screen.insert_text(&"word ".repeat(40));
        screen.draw().unwrap();
        assert_eq!(screen.frame().prompt.height, 8);
        assert_eq!(screen.frame_height(), 12);
    }

    #[test]
    fn a_list_keeps_the_frame_off_the_transcript() {
        // The frame's first row is blank whatever it shows: a candidate list
        // and a chooser's header both start on the row under it, so neither
        // reads as the last line of the block above.
        let row = |screen: &Screen, y: u16| -> String {
            screen
                .test_buffer()
                .content
                .chunks(40)
                .nth(y as usize)
                .expect("row")
                .iter()
                .map(|cell| cell.symbol())
                .collect()
        };
        let mut screen = Screen::test_screen(40, 14);
        set_commands(&mut screen, vec!["/one".into(), "/two".into()]);
        screen.insert_text("/");
        screen.draw().unwrap();
        let top = screen.frame_top();
        assert_eq!(screen.frame().list.y, top + 1);
        assert_eq!(row(&screen, top).trim_end(), "");
        assert_eq!(row(&screen, top + 1).trim_end(), "   /one");
        // A chooser's header is under the same blank row.
        screen.take();
        screen.set_menu("Header", vec!["one".into()], false);
        screen.draw().unwrap();
        let top = screen.frame_top();
        assert_eq!(screen.frame().list.y, top + 1);
        assert_eq!(row(&screen, top).trim_end(), "");
        assert_eq!(row(&screen, top + 1).trim(), "Header");
    }

    #[test]
    fn the_prompt_grows_with_its_lines_and_the_cursor_stays_in_the_box() {
        let mut screen = Screen::test_screen(40, 10);
        for line in ["one", "two", "three"] {
            typed(&mut screen, line);
            screen.apply_key(ctrl('j'));
        }
        typed(&mut screen, "four");
        screen.draw().unwrap();
        // Four lines, four rows of box: it grows with them instead of
        // scrolling inside three.
        let frame = screen.frame();
        assert_eq!(frame.prompt.height, 6);
        let row = |screen: &Screen, y: u16| -> String {
            let at = y as usize * 40;
            screen.test_buffer().content[at..at + 40]
                .iter()
                .map(|cell| cell.symbol())
                .collect()
        };
        for (n, line) in ["one", "two", "three", "four"].iter().enumerate() {
            assert!(
                row(&screen, frame.prompt.y + 1 + n as u16).contains(line),
                "row {n} of the box is not {line}"
            );
        }
        // The cursor is the window's row, not the buffer's: the row it sits on
        // is inside the box, never on the border below it.
        let cursor = screen.term.cursor();
        assert_eq!(cursor.y, frame.prompt.y + 4);
        assert_eq!(cursor.x, 3 + 4);
    }

    #[test]
    fn a_prompt_taller_than_the_terminal_scrolls_inside_its_rows() {
        let mut screen = Screen::test_screen(40, 10);
        for n in 1..=10 {
            typed(&mut screen, &format!("l{n}"));
            screen.apply_key(ctrl('j'));
        }
        screen.draw().unwrap();
        // The box takes what the terminal can give and no more: the rows above
        // its window are the scrollback's, and the cursor's line is the last.
        let frame = screen.frame();
        assert_eq!(
            frame.prompt.height, 5,
            "the status and its blank row take a row from the box"
        );
        let row = |screen: &Screen, y: u16| -> String {
            let at = y as usize * 40;
            screen.test_buffer().content[at..at + 40]
                .iter()
                .map(|cell| cell.symbol())
                .collect()
        };
        // Ten lines and the empty row after the last break, three of them
        // shown: l9, l10 and the line being typed.
        assert!(row(&screen, frame.prompt.y + 1).contains("l9"));
        assert!(row(&screen, frame.prompt.y + 3).trim_end().ends_with('│'));
        let cursor = screen.term.cursor();
        assert_eq!(cursor.y, frame.prompt.y + 3);
    }

    #[test]
    fn an_alert_takes_the_row_the_info_would_use() {
        let mut screen = Screen::test_screen(40, 10);
        screen.set_status("Thinking…");
        screen.set_info([
            (Info::Selection, "p/m".to_string()),
            (Info::Level, "default".to_string()),
        ]);
        screen.set_alert(Some("press ESC again to interrupt"));
        screen.draw().unwrap();
        let text: String = screen
            .test_buffer()
            .content
            .chunks(40)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("press ESC again to interrupt"), "{text}");
        // The question is whole, so the metadata it outranks is not drawn;
        // the pending row is above it with its own status.
        assert!(!text.contains("p/m · default"), "{text}");
        assert!(text.contains("Thinking…"), "{text}");
    }

    fn press(screen: &mut Screen, code: KeyCode, modifiers: KeyModifiers) -> Action {
        screen.apply_key(KeyEvent::new(code, modifiers))
    }

    fn typed(screen: &mut Screen, text: &str) {
        for c in text.chars() {
            press(screen, KeyCode::Char(c), KeyModifiers::NONE);
        }
    }

    #[test]
    fn tab_completes_a_path_and_a_directory_keeps_the_list_open() {
        fn file(line: &str, _cursor: usize) -> Vec<String> {
            vec![format!("{line}.rs")]
        }
        fn dir(line: &str, _cursor: usize) -> Vec<String> {
            vec![format!("{line}/")]
        }
        let mut screen = Screen::test_screen(40, 10);
        screen.set_completer(file);
        typed(&mut screen, "src/ui");
        press(&mut screen, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "src/ui.rs ");
        let mut screen = Screen::test_screen(40, 10);
        screen.set_completer(dir);
        typed(&mut screen, "src/ui");
        press(&mut screen, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            screen.ed.buf, "src/ui/",
            "a directory does not end the list"
        );
        // A screen without a completer leaves the line alone: the slash
        // commands are all that Tab knows.
        let mut screen = Screen::test_screen(40, 10);
        typed(&mut screen, "src/ui");
        press(&mut screen, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "src/ui");

        // An absolute path is a path, not a slash command: a second `/` in the
        // first word settles it.
        let mut screen = Screen::test_screen(40, 10);
        screen.set_completer(file);
        typed(&mut screen, "/tmp/ax");
        press(&mut screen, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "/tmp/ax.rs ");
        // And a slash word is still a command, not a path from the root.
        let mut screen = Screen::test_screen(40, 10);
        screen.set_completer(file);
        set_commands(&mut screen, vec!["/model".into(), "/model a/b".into()]);
        typed(&mut screen, "/mod");
        press(&mut screen, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "/model ");
    }

    /// A path completed mid-line leaves the cursor after the path, not at the
    /// end of the message, and gets no space there: the words after it stay
    /// where the user typed them.
    #[test]
    fn tab_in_the_middle_of_a_line_keeps_the_cursor_after_the_path() {
        fn file(_line: &str, _cursor: usize) -> Vec<String> {
            vec!["cp src/ui.rs now".to_string()]
        }
        let mut screen = Screen::test_screen(40, 10);
        screen.set_completer(file);
        screen.insert_text("cp @src/ui now");
        screen.ed.cursor = 10;
        press(&mut screen, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "cp src/ui.rs now", "no space before `now`");
        assert_eq!(screen.ed.cursor, 12, "the cursor sits after `ui.rs`");
    }

    /// An `@` list stays open across Tab — a lone file included, and a
    /// directory lists what is inside it — and Enter takes the marked path,
    /// drops the `@`, closes the list and sends nothing.
    #[test]
    fn an_at_list_stays_open_until_enter_takes_a_path() {
        fn tree(line: &str, _cursor: usize) -> Vec<String> {
            let (head, word) = line.rsplit_once(' ').unwrap_or(("", line));
            let head = if line.contains(' ') {
                format!("{head} ")
            } else {
                String::new()
            };
            let found: &[&str] = match word {
                "@s" => &["@src/"],
                "@src/" => &["@src/app.rs", "@src/ui.rs"],
                "@src/u" | "@src/ui.rs" => &["@src/ui.rs"],
                _ => &[],
            };
            found.iter().map(|path| format!("{head}{path}")).collect()
        }
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut screen = Screen::test_screen(40, 10);
        screen.set_completer(tree);
        screen.insert_text("look @s");
        screen.apply_key(key(KeyCode::Tab));
        assert_eq!(screen.ed.buf, "look @src/");
        assert_eq!(
            screen.hint_rows().0,
            vec!["src/app.rs", "src/ui.rs"],
            "the directory's entries are listed, without the @"
        );
        screen.apply_key(key(KeyCode::Down));
        screen.apply_key(key(KeyCode::Tab));
        assert_eq!(
            screen.ed.buf, "look @src/ui.rs",
            "no space: the list is open"
        );
        assert!(!screen.hints().0.is_empty());
        assert!(matches!(
            screen.apply_key(key(KeyCode::Enter)),
            Action::None
        ));
        assert_eq!(screen.ed.buf, "look src/ui.rs ");
        assert!(screen.hints().0.is_empty(), "Enter closed the list");
        assert!(matches!(
            screen.apply_key(key(KeyCode::Enter)),
            Action::Submit
        ));

        // Enter takes the marked row even when Tab never ran, and a path in
        // the middle of the line keeps the words after it.
        let mut screen = Screen::test_screen(40, 10);
        screen.set_completer(|line, _| {
            if line.starts_with("cp @src/u ") {
                vec!["cp @src/ui.rs now".to_string()]
            } else {
                Vec::new()
            }
        });
        screen.insert_text("cp @src/u now");
        screen.ed.cursor = 9;
        assert!(matches!(
            screen.apply_key(key(KeyCode::Enter)),
            Action::None
        ));
        assert_eq!(screen.ed.buf, "cp src/ui.rs now");
        assert_eq!(screen.ed.cursor, 12, "the cursor sits after `ui.rs`");
        // An `@` with nothing to list is text: Enter sends it.
        let mut screen = Screen::test_screen(40, 10);
        screen.set_completer(tree);
        screen.insert_text("mail me @home");
        assert!(matches!(
            screen.apply_key(key(KeyCode::Enter)),
            Action::Submit
        ));
    }

    #[test]
    fn history_walks_and_gives_the_draft_back() {
        let mut screen = Screen::test_screen(40, 10);
        screen.set_history(vec!["one".into(), "two".into(), "three".into()]);
        typed(&mut screen, "draft");
        press(&mut screen, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "three");
        press(&mut screen, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "two");
        press(&mut screen, KeyCode::Up, KeyModifiers::NONE);
        press(&mut screen, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "one", "the oldest is the last step");
        press(&mut screen, KeyCode::Down, KeyModifiers::NONE);
        press(&mut screen, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "three");
        press(&mut screen, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "draft", "down from the newest restores it");
    }

    /// Ctrl-C settles the line without submitting it: the prompt clears, but
    /// the line is still a history step, so Up brings back what was
    /// cancelled. A cancelled blank is not a step, and a repeat of the newest
    /// is not either — the one rule the file and the walk share, so a line
    /// that is older than the newest gains a step on Ctrl-C exactly as it
    /// would on Enter.
    #[test]
    fn a_cancelled_line_stays_a_history_step() {
        let mut screen = Screen::test_screen(40, 10);
        screen.set_history(vec!["old".into()]);
        typed(&mut screen, "cancelled");
        assert_eq!(
            screen.apply_key(ctrl('c')),
            Action::Dropped,
            "the line is handed back so the caller remembers it on disk"
        );
        assert_eq!(screen.ed.buf, "", "Ctrl-C drops what was typed");
        assert_eq!(
            screen.recall.history,
            vec!["old".to_string(), "cancelled".to_string()]
        );
        press(&mut screen, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "cancelled", "Up brings the line back");
        press(&mut screen, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "", "down from the newest is the empty draft");

        // A blank cancelled is not a step.
        typed(&mut screen, "  ");
        press(&mut screen, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(screen.recall.history.len(), 2);

        // A repeat of the newest is not a step, on the walk as on the file:
        // the same rule keeps the two in agreement.
        typed(&mut screen, "newest");
        press(&mut screen, KeyCode::Enter, KeyModifiers::NONE);
        screen.commit();
        assert_eq!(screen.recall.history.last().unwrap(), "newest");
        typed(&mut screen, "newest");
        press(&mut screen, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(
            screen.recall.history.last().unwrap(),
            "newest",
            "no second `newest`"
        );
        // Cancelling a line that is not the newest is a step, as submitting it
        // would be; the walk restarts from the step it just pushed.
        typed(&mut screen, "older");
        press(&mut screen, KeyCode::Enter, KeyModifiers::NONE);
        screen.commit();
        typed(&mut screen, "newest");
        press(&mut screen, KeyCode::Enter, KeyModifiers::NONE);
        screen.commit();
        let len = screen.recall.history.len();
        press(&mut screen, KeyCode::Up, KeyModifiers::NONE);
        press(&mut screen, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "older", "the walk reaches the older line");
        press(&mut screen, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(screen.recall.history.len(), len + 1, "and it was a step");
        press(&mut screen, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "older", "from the step it pushed");
    }

    #[test]
    fn a_pasted_block_keeps_the_rows_it_was_typed_on() {
        let mut screen = Screen::test_screen(40, 24);
        screen.echo_user("alpha one\nbeta two\ngamma three");
        screen.flush();
        let rows = screen.transcript();
        let echo: Vec<&String> = rows.iter().filter(|row| row.contains('█')).collect();
        assert_eq!(echo.len(), 3, "{rows:?}");
        assert!(echo[0].contains("alpha one"), "{rows:?}");
        assert!(echo[1].contains("beta two"), "{rows:?}");
        assert!(echo[2].contains("gamma three"), "{rows:?}");
        // A block that ended in a newline leaves no empty row of its own.
        let mut screen = Screen::test_screen(40, 24);
        screen.echo_user("only one\n");
        screen.flush();
        let rows = screen.transcript();
        assert_eq!(
            rows.iter().filter(|row| row.contains('█')).count(),
            1,
            "{rows:?}"
        );
        packed(&mut screen);
    }

    #[test]
    fn a_committed_line_is_remembered_once() {
        let mut screen = Screen::test_screen(40, 10);
        screen.set_history(vec!["old".into()]);
        typed(&mut screen, "new");
        press(&mut screen, KeyCode::Enter, KeyModifiers::NONE);
        screen.commit();
        assert_eq!(
            screen.recall.history,
            vec!["old".to_string(), "new".to_string()]
        );
        typed(&mut screen, "new");
        press(&mut screen, KeyCode::Enter, KeyModifiers::NONE);
        screen.commit();
        assert_eq!(screen.recall.history.len(), 2, "a repeat is not a step");
        typed(&mut screen, " hidden");
        press(&mut screen, KeyCode::Enter, KeyModifiers::NONE);
        screen.commit();
        assert_eq!(screen.recall.history.len(), 2, "a leading space stays out");
    }

    /// A line of spaces submits nothing, so it leaves nothing behind either:
    /// no `█` block, no history step.
    #[test]
    fn a_blank_line_leaves_no_block() {
        let mut screen = Screen::test_screen(40, 10);
        screen.set_history(vec!["old".into()]);
        typed(&mut screen, "   ");
        press(&mut screen, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(screen.commit(), "   ", "the line still comes back");
        assert!(screen.transcript().is_empty(), "no block was written");
        assert_eq!(screen.recall.history, vec!["old".to_string()]);
    }

    #[test]
    fn an_arrow_prefers_the_candidate_list_to_the_history() {
        let mut screen = Screen::test_screen(40, 10);
        screen.set_history(vec!["one".into()]);
        set_commands(&mut screen, vec!["/model a/b".into(), "/model a/c".into()]);
        typed(&mut screen, "/model ");
        press(&mut screen, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(
            screen.ed.buf, "/model ",
            "the marked row moved, not the line"
        );
        assert_eq!(screen.selection.as_ref().unwrap().at, 1);
        // No list: the same key walks the history.
        let mut screen = Screen::test_screen(40, 10);
        screen.set_history(vec!["one".into()]);
        press(&mut screen, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "one");
    }

    #[test]
    fn ctrl_r_finds_a_line_without_submitting_it() {
        let mut screen = Screen::test_screen(40, 10);
        screen.set_history(vec!["fix the parser".into(), "run tests".into()]);
        typed(&mut screen, "draft");
        press(&mut screen, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert!(screen.search_label().is_some());
        typed(&mut screen, "FIX");
        assert_eq!(screen.ed.buf, "fix the parser", "the match previews");
        assert!(matches!(
            screen.apply_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Action::None
        ));
        assert_eq!(screen.ed.buf, "fix the parser", "accepted, not submitted");
        assert!(screen.search_label().is_none());

        // Esc gives the draft back and leaves nothing else behind.
        let mut screen = Screen::test_screen(40, 10);
        screen.set_history(vec!["one".into()]);
        typed(&mut screen, "mine");
        press(&mut screen, KeyCode::Char('r'), KeyModifiers::CONTROL);
        typed(&mut screen, "one");
        assert_eq!(screen.ed.buf, "one");
        press(&mut screen, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(screen.ed.buf, "mine");
        assert!(screen.search_label().is_none());

        // Ctrl+R steps to an older match.
        let mut screen = Screen::test_screen(40, 10);
        screen.set_history(vec!["one thing".into(), "one more".into()]);
        press(&mut screen, KeyCode::Char('r'), KeyModifiers::CONTROL);
        typed(&mut screen, "one");
        assert_eq!(screen.ed.buf, "one more");
        press(&mut screen, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert_eq!(screen.ed.buf, "one thing");
    }

    #[test]
    fn editing_keys_do_not_need_a_terminal() {
        let mut screen = Screen::test_screen(40, 10);
        for c in ['a', 'b', 'c'] {
            screen.apply_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert_eq!(screen.ed.buf, "abc");
        screen.apply_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        screen.apply_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(screen.ed.buf, "ac");
        assert!(matches!(
            screen.apply_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Action::Submit
        ));
    }

    #[test]
    fn ctrl_j_starts_a_line() {
        let mut screen = Screen::test_screen(40, 10);
        screen.apply_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        screen.apply_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(screen.ed.buf, "\na");
    }

    #[test]
    fn chooser_renders_and_takes_keys() {
        let mut screen = Screen::test_screen(40, 14);
        screen.set_menu("Header", vec!["one".into(), "two".into()], false);
        screen.draw().unwrap();
        let text: Vec<String> = screen
            .test_buffer()
            .content
            .chunks(40)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        let text = text.join("\n");
        assert!(text.contains("Header"), "{text}");
        assert!(text.contains("one"), "{text}");
        assert!(text.contains("two"), "{text}");
        assert!(matches!(
            screen.apply_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            Action::MenuStep(1)
        ));
        assert!(matches!(
            screen.apply_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Action::MenuAccept
        ));
        // Delete is the chooser's while it is open and no query is typed, and
        // the line's otherwise: forward-deleting a query edits the query.
        assert!(matches!(
            screen.apply_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)),
            Action::MenuDelete
        ));
        screen.insert_text("ab");
        screen.apply_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        assert!(!matches!(
            screen.apply_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)),
            Action::MenuDelete
        ));
        assert_eq!(screen.take(), "b");
        screen.clear_menu(true);
        screen.clear_menu(true);
        assert!(!matches!(
            screen.apply_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)),
            Action::MenuDelete
        ));
    }

    #[test]
    fn a_chooser_opens_on_the_row_it_was_given() {
        let mut screen = Screen::test_screen(40, 14);
        let rows: Vec<String> = (0..40).map(|i| format!("row {i}")).collect();
        screen.set_menu("Models", rows, false);
        screen.menu_select(30);
        assert_eq!(screen.menu_selected(), 30);
        screen.draw().unwrap();
        let text: String = screen
            .test_buffer()
            .content
            .chunks(40)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<String>>()
            .join("\n");
        // The window followed the marker instead of showing the rows above it.
        assert!(text.contains("row 30"), "{text}");
        assert!(!text.contains("row 0 "), "{text}");
        // Past the end it lands on the last row, where the arrows stop anyway.
        screen.menu_select(400);
        assert_eq!(screen.menu_selected(), 39);
    }

    /// A chooser clamps: the arrows stop at the ends and do not ring. Only the
    /// candidate list wraps, because Tab walks it as a repeat action.
    #[test]
    fn a_chooser_mark_stops_at_both_ends() {
        let mut screen = Screen::test_screen(40, 14);
        screen.set_menu("Models", vec!["one".into(), "two".into()], false);
        screen.draw().unwrap();
        screen.menu_move(-1);
        assert_eq!(screen.menu_selected(), 0, "up on the first row stays");
        screen.menu_move(1);
        assert_eq!(screen.menu_selected(), 1);
        screen.menu_move(1);
        assert_eq!(screen.menu_selected(), 1, "down on the last row stays");
    }

    #[test]
    fn typing_at_startup_drops_the_chooser_without_a_trace() {
        let mut screen = Screen::test_screen(40, 12);
        screen.set_menu("Resume", vec!["one".into(), "two".into()], true);
        screen.insert_text("h");
        assert!(screen.menu.is_none());
        assert_eq!(screen.ed.buf, "h");
        // No block was written: the list is gone, not reprinted above the prompt.
        assert!(screen.last.is_none());
        // `/sessions` searches instead, so its chooser waits for the line.
        screen.set_menu("Sessions", vec!["one".into()], false);
        screen.insert_text("x");
        assert!(screen.menu.is_some());
    }

    #[test]
    fn the_first_key_that_drops_the_startup_chooser_is_painted() {
        let mut screen = Screen::test_screen(40, 12);
        screen.set_menu("Resume", vec!["one".into()], true);
        screen.apply_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        assert_eq!(screen.ed.buf, "/");
        assert!(
            screen.is_dirty(),
            "the character after the drop is a change"
        );
        screen.repaint();
        let text: String = screen
            .test_buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("│ / "), "{text}");
    }

    #[test]
    fn prompt_and_commit_work_without_a_terminal() {
        let mut screen = Screen::test_screen(40, 10);
        assert!(screen.is_empty());
        screen.insert_text("hello");
        assert_eq!(screen.take(), "hello");
        assert!(screen.is_empty());
        screen.insert_text("hi");
        assert_eq!(screen.commit(), "hi");
        assert!(screen.is_empty());
        screen.set_status("Thinking…");
        assert_eq!(screen.status(), "Thinking…");
    }

    #[test]
    fn tab_cycles_the_candidates() {
        let mut screen = Screen::test_screen(40, 10);
        set_commands(
            &mut screen,
            vec!["/exit".into(), "/explore".into(), "/help".into()],
        );
        // `/help` holds an `e` too, so the cycle is asked for with a word that
        // only two of them match.
        for c in ['/', 'e', 'x'] {
            screen.apply_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        screen.apply_key(tab);
        assert_eq!(screen.ed.buf, "/exit");
        screen.apply_key(tab);
        assert_eq!(screen.ed.buf, "/explore");
        screen.apply_key(tab);
        assert_eq!(screen.ed.buf, "/exit");
        // An edit ends the list: the next Tab starts from the text again.
        screen.apply_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE));
        assert_eq!(screen.ed.buf, "/exitp");
        screen.apply_key(tab);
        assert_eq!(screen.ed.buf, "/exitp");
        screen.apply_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        // One candidate left: Tab finishes it and ends the list.
        screen.apply_key(tab);
        assert_eq!(screen.ed.buf, "/exit ");
        assert!(screen.selection.is_none());
    }

    #[test]
    fn tab_finishes_a_lone_candidate_with_a_space() {
        let mut screen = Screen::test_screen(40, 10);
        set_commands(&mut screen, vec!["/help".into(), "/exit".into()]);
        screen.insert_text("/h");
        screen.apply_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(screen.ed.buf, "/help ");
        assert!(screen.selection.is_none());
        // Free text after the first argument is the user's: Tab leaves it
        // alone.
        screen.insert_text("/model");
        screen.insert_text(" a/b");
        screen.apply_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(screen.ed.buf, "/help /model a/b");
    }

    #[test]
    fn tab_completes_the_first_argument() {
        let mut screen = Screen::test_screen(40, 10);
        set_commands(
            &mut screen,
            vec![
                "/model".into(),
                "/model one/big".into(),
                "/model two/small".into(),
            ],
        );
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        // A bare name completes names alone: a model line is not a prefix it
        // can land on.
        screen.insert_text("/model");
        screen.apply_key(tab);
        assert_eq!(screen.ed.buf, "/model ");
        // Only then does the argument list itself.
        assert_eq!(
            screen.hints(),
            (vec!["/model one/big".into(), "/model two/small".into()], 0)
        );
        screen.apply_key(tab);
        assert_eq!(screen.ed.buf, "/model one/big");
        screen.apply_key(tab);
        assert_eq!(screen.ed.buf, "/model two/small");
        // The typed argument narrows the set; one left finishes the line.
        screen.take();
        screen.insert_text("/model tw");
        screen.apply_key(tab);
        assert_eq!(screen.ed.buf, "/model two/small ");
        assert!(screen.selection.is_none());
        // A second word is free text: no candidates, no fill.
        screen.take();
        screen.insert_text("/model one/big now");
        screen.apply_key(tab);
        assert_eq!(screen.ed.buf, "/model one/big now");
    }

    #[test]
    fn arrows_move_the_marker_and_leave_the_line_alone() {
        let mut screen = Screen::test_screen(40, 10);
        set_commands(&mut screen, vec!["/skill:ship".into(), "/skills".into()]);
        screen.insert_text("/sk");
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        // The list starts on its first row, so the first press moves off it.
        assert_eq!(screen.hints().1, 0);
        screen.apply_key(key(KeyCode::Down));
        assert_eq!(screen.hints().1, 1);
        assert_eq!(screen.ed.buf, "/sk");
        // Both ends wrap.
        screen.apply_key(key(KeyCode::Down));
        assert_eq!(screen.hints().1, 0);
        screen.apply_key(key(KeyCode::Up));
        assert_eq!(screen.hints().1, 1);
        // Up and down agree on where they landed, and Tab takes it.
        screen.apply_key(key(KeyCode::Up));
        screen.apply_key(key(KeyCode::Down));
        assert_eq!(screen.hints().1, 1);
        screen.apply_key(key(KeyCode::Tab));
        assert_eq!(screen.ed.buf, "/skills");
        // Nothing to mark: the arrows leave the line alone.
        screen.take();
        screen.insert_text("hello");
        screen.apply_key(key(KeyCode::Up));
        assert_eq!(screen.ed.buf, "hello");
    }

    #[test]
    fn enter_runs_the_marked_candidate() {
        let mut screen = Screen::test_screen(40, 10);
        set_commands(&mut screen, vec!["/skill:ship".into(), "/skills".into()]);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        // A list nobody stepped through runs its first row: the mark is the
        // choice, whether the marker was moved or not.
        screen.insert_text("/sk");
        screen.apply_key(key(KeyCode::Enter));
        assert_eq!(screen.take(), "/skill:ship");
        // A marker that was moved makes the line that row.
        screen.insert_text("/sk");
        screen.apply_key(key(KeyCode::Down));
        assert_eq!(screen.ed.buf, "/sk");
        screen.apply_key(key(KeyCode::Enter));
        assert_eq!(screen.take(), "/skills");
        // An edit drops the step, not the list: Enter takes its first row.
        screen.insert_text("/sk");
        screen.apply_key(key(KeyCode::Down));
        screen.apply_key(key(KeyCode::Char('i')));
        assert_eq!(screen.ed.buf, "/ski");
        screen.apply_key(key(KeyCode::Enter));
        assert_eq!(screen.take(), "/skill:ship");
        // A line that is already the marked row submits as it stands.
        screen.insert_text("/skill:ship");
        screen.apply_key(key(KeyCode::Enter));
        assert_eq!(screen.take(), "/skill:ship");
    }

    /// Tab and Enter take a fuzzy list like a prefix one: the marked row is
    /// what fills the line, and Enter runs it.
    #[test]
    fn a_fuzzy_line_is_filled_and_run() {
        let mut screen = Screen::test_screen(40, 10);
        set_commands(&mut screen, vec!["/help".into(), "/model".into()]);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        screen.insert_text("/hp");
        screen.apply_key(key(KeyCode::Tab));
        assert_eq!(screen.ed.buf, "/help ", "a lone hit finishes the line");
        screen.take();
        screen.insert_text("/hp");
        screen.apply_key(key(KeyCode::Enter));
        assert_eq!(screen.take(), "/help");
    }

    /// A path is a fragment of a message, not something to run: Enter submits
    /// the line as it was typed, and the list stays Tab's.
    #[test]
    fn enter_never_completes_a_path() {
        fn file(_line: &str, _cursor: usize) -> Vec<String> {
            vec!["why does src/ui.rs wrap?".to_string()]
        }
        let mut screen = Screen::test_screen(40, 10);
        screen.set_completer(file);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        screen.insert_text("why does src/ui wrap?");
        screen.apply_key(key(KeyCode::Enter));
        assert_eq!(screen.take(), "why does src/ui wrap?");
        // The same line completes on Tab, which is the only key that writes a
        // candidate onto it.
        screen.insert_text("why does src/ui wrap?");
        screen.apply_key(key(KeyCode::Tab));
        // A lone candidate finishes the line with a space, as Tab always did.
        assert_eq!(screen.ed.buf, "why does src/ui.rs wrap? ");
        assert_eq!(screen.take(), "why does src/ui.rs wrap? ");
    }

    /// The rows a path list shows are the completed path alone: the message
    /// around the token is on the prompt already, and echoing it back turned
    /// the list into a copy of what was typed. A command row is the whole
    /// line, because that is what would run.
    #[test]
    fn a_path_list_shows_the_path_and_a_command_list_the_line() {
        fn file(_line: &str, _cursor: usize) -> Vec<String> {
            vec![
                "look at src/ui.rs".to_string(),
                "look at src/ui_test.rs".to_string(),
            ]
        }
        let mut screen = Screen::test_screen(60, 10);
        screen.set_completer(file);
        for c in "look at @src/ui".chars() {
            screen.insert_char(c);
        }
        assert_eq!(
            screen.hint_rows().0,
            vec!["src/ui.rs".to_string(), "src/ui_test.rs".to_string()]
        );
        // What Tab puts on the line is still the whole line, around the token
        // it completes.
        assert_eq!(
            screen.hints().0,
            vec![
                "look at src/ui.rs".to_string(),
                "look at src/ui_test.rs".to_string()
            ]
        );
        screen.apply_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(screen.ed.buf, "look at src/ui.rs");
        // A command list is untouched: its rows are the lines it would run.
        screen.set_completer(|_, _| Vec::new());
        screen.take();
        set_commands(&mut screen, vec!["/model".into(), "/model one/big".into()]);
        screen.insert_text("/model /b");
        assert_eq!(screen.hint_rows().0, vec!["/model one/big".to_string()]);
        screen.take();
        screen.insert_text("/mo");
        assert_eq!(screen.hint_rows().0, vec!["/model".to_string()]);
    }

    /// The invariant: one blank row between two blocks, never two, and never a
    /// blank row at either end of the transcript.
    fn packed(screen: &mut Screen) {
        let rows = screen.transcript();
        let blank = |row: &String| row.trim().is_empty();
        for pair in rows.windows(2) {
            assert!(
                !(blank(&pair[0]) && blank(&pair[1])),
                "two blank rows in {rows:?}"
            );
        }
        assert!(rows.first().is_some_and(|row| !blank(row)), "{rows:?}");
        assert!(rows.last().is_some_and(|row| !blank(row)), "{rows:?}");
    }

    #[test]
    fn a_command_and_its_answer_are_one_blank_row_apart() {
        let mut screen = Screen::test_screen(40, 24);
        screen.insert_text("/thinking");
        screen.commit();
        screen.output("thinking: high\n\n");
        assert_eq!(
            screen.transcript(),
            [" █ /thinking", "", " thinking: high"],
            "the frame's rows are below the transcript, not inside it"
        );
        packed(&mut screen);
    }

    #[test]
    fn nothing_a_session_does_leaves_a_blank_row_in_the_transcript() {
        let mut screen = Screen::test_screen(40, 24);
        set_commands(
            &mut screen,
            vec![
                "/alpha".into(),
                "/alpha one".into(),
                "/alpha two".into(),
                "/beta".into(),
            ],
        );
        let key = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        screen.insert_text("hello");
        screen.commit();
        packed(&mut screen);
        screen.output("a reply\n\n");
        packed(&mut screen);
        // The candidate list comes and goes while a command is typed: the frame
        // has the rows for it either way, so the transcript does not move.
        for c in "/alpha".chars() {
            screen.apply_key(key(c));
            screen.repaint();
            packed(&mut screen);
        }
        screen.apply_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        screen.repaint();
        packed(&mut screen);
        screen.commit();
        screen.output("another reply\n");
        packed(&mut screen);
        // A chooser is the other frame and gives its rows back; what it commits
        // to the transcript lands under the block before it.
        screen.set_menu("Sessions", vec!["one".into(), "two".into()], false);
        screen.repaint();
        packed(&mut screen);
        screen.clear_menu(true);
        packed(&mut screen);
        // Resuming from a chooser: the list vanishes without a trace and the
        // session's own transcript replays into the rows it gave back.
        screen.set_menu("Sessions", vec!["one".into(), "two".into()], false);
        screen.repaint();
        screen.clear_menu(false);
        screen.output("Resumed: a title");
        packed(&mut screen);
        screen.echo_user("the old question");
        packed(&mut screen);
        // A resize reflows the terminal and moves the frame; nothing it moves
        // may land between two blocks.
        screen.invalidate();
        screen.repaint();
        packed(&mut screen);
        screen.output("a third reply\n");
        packed(&mut screen);
    }

    #[test]
    fn the_frame_follows_what_it_shows() {
        let mut screen = Screen::test_screen(40, 24);
        let height = screen.term.size().unwrap().height;
        fn check(screen: &mut Screen, want: u16, height: u16) {
            screen.draw().unwrap();
            assert_eq!(screen.frame_height(), want);
            assert_eq!(screen.frame_top(), height - want);
        }
        // An idle prompt is a blank row, its own row, a blank row, the status
        // and the row under that: nothing is kept for a list that is not there.
        check(&mut screen, 7, height);
        // Candidates take rows while they are shown and give them back after;
        // one of them is the blank row above the list.
        set_commands(
            &mut screen,
            vec!["/one".into(), "/two".into(), "/three".into()],
        );
        screen.insert_text("/");
        check(&mut screen, 11, height);
        screen.take();
        check(&mut screen, 7, height);
        // A prompt that wraps asks for the rows it fills, one per line, and
        // the terminal is the only thing that stops it.
        screen.insert_text(&"word ".repeat(40));
        check(&mut screen, 12, height);
        screen.take();
        check(&mut screen, 7, height);
        // A chooser is a window over the transcript, so it is the one part the
        // terminal sizes; its header keeps a blank row under the transcript.
        screen.set_menu("Header", vec!["one".into(), "two".into()], false);
        check(&mut screen, 8 + (height / 3).clamp(2, 10), height);
        screen.clear_menu(false);
        check(&mut screen, 7, height);
    }

    /// A resize rewraps what axe drew: the frame stays on the bottom and the
    /// transcript is laid out again at the new width.
    #[test]
    fn a_resize_leaves_the_frame_on_the_bottom() {
        let mut screen = Screen::test_screen(40, 24);
        screen.echo_user("a question");
        screen.output(&format!("{}\n", "word ".repeat(20)));
        screen.draw().unwrap();
        assert_eq!(screen.frame_height(), 7);
        let frame = screen.frame();
        assert_eq!(frame.prompt.y, 24 - 6, "the box is at the bottom");
        let wide = screen.transcript().len();
        let rows = screen.transcript();
        assert!(rows.iter().any(|row| row.contains("word word")), "{rows:?}");
        // Narrower: the same text takes more rows and the frame does not move.
        match &mut screen.term {
            Term::Test(term) => term.backend_mut().resize(20, 24),
            Term::Real { .. } => unreachable!(),
        }
        screen.invalidate();
        screen.draw().unwrap();
        let narrow = screen.transcript();
        assert!(narrow.len() > wide, "{narrow:?}");
        assert_eq!(screen.frame_height(), 7);
        let frame = screen.frame();
        assert_eq!(frame.prompt.y, 24 - 6);
        // The box is drawn at the bottom row the layout gave it, and nothing of
        // an older one is left above it.
        let rows: Vec<String> = screen
            .test_buffer()
            .content
            .chunks(20)
            .map(row_text)
            .collect();
        assert!(rows[frame.prompt.y as usize].starts_with(' '), "{rows:?}");
        assert!(rows[frame.prompt.y as usize].contains('┌'), "{rows:?}");
    }

    #[test]
    fn a_terminal_too_short_for_the_frame_still_has_a_prompt_row() {
        // The frame asks for nine rows and a short terminal gives it fewer: the
        // prompt keeps a row inside what there is, and the list and the blank
        // rows are what give way. Drawing it used to reach past the buffer.
        for height in 2u16..=6 {
            let mut screen = Screen::test_screen(20, height);
            set_commands(&mut screen, vec!["/one".into()]);
            screen.insert_text("/");
            screen.draw().unwrap();
            let frame = screen.frame();
            let size = screen.term.size().unwrap();
            assert!(frame.prompt.height >= 1, "height {height}");
            assert!(
                frame.prompt.y + frame.prompt.height <= size.height,
                "height {height}: the prompt reaches past the screen"
            );
        }
    }

    #[test]
    fn a_run_of_kills_yanks_back_whole_and_a_motion_ends_it() {
        let mut screen = Screen::test_screen(40, 10);
        typed(&mut screen, "one two three");
        screen.apply_key(ctrl('w'));
        screen.apply_key(ctrl('w'));
        screen.apply_key(ctrl('y'));
        assert_eq!(screen.ed.buf, "one two three");
        // A motion between two kills starts the slot over.
        screen.apply_key(ctrl('w'));
        screen.apply_key(ctrl('b'));
        screen.apply_key(ctrl('w'));
        assert_eq!(screen.ed.killed, "two", "not \"twothree\"");
    }

    #[test]
    fn hints_are_listed_above_the_prompt() {
        let mut screen = Screen::test_screen(20, 24);
        set_commands(
            &mut screen,
            vec!["/skills".into(), "/skill:ship".into(), "/sessions".into()],
        );
        screen.insert_text("/sk");
        let (hints, at) = screen.hints();
        assert_eq!(hints, vec!["/skills", "/skill:ship"]);
        assert_eq!(at, 0);
        screen.draw().unwrap();
        let layout = screen.frame();
        let rows: Vec<String> = screen
            .test_buffer()
            .content
            .chunks(20)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        // One blank cell of margin, then the prompt at the bottom of its box,
        // then the list in the rows above it: a list that appears moves
        // nothing.
        let typed = rows[layout.prompt.bottom() as usize - 2].trim_end();
        assert!(
            typed.starts_with(" │ /sk") && typed.ends_with('│'),
            "{typed}"
        );
        assert_eq!(rows[layout.list.y as usize].trim_end(), "   /skills");
        assert_eq!(
            rows[layout.list.y as usize + 1].trim_end(),
            "   /skill:ship"
        );
        // The marked row is the bright one.
        let cell = |x: u16, y: u16| screen.test_buffer()[(x, y)].clone();
        assert_eq!(cell(3, layout.list.y).fg, Color::Cyan);
        assert_ne!(cell(3, layout.list.y + 1).fg, Color::Cyan);
        // After a step the whole set stays listed, with the buffer on the
        // second one.
        screen.apply_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(screen.ed.buf, "/skills");
        assert_eq!(
            screen.hints(),
            (vec!["/skills".into(), "/skill:ship".into()], 0)
        );
        screen.apply_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(screen.ed.buf, "/skill:ship");
        assert_eq!(screen.hints().1, 1);
    }

    #[test]
    fn short_terminal_lists_fewer_candidates() {
        let mut screen = Screen::test_screen(20, 11);
        set_commands(
            &mut screen,
            vec![
                "/c1".into(),
                "/c2".into(),
                "/c3".into(),
                "/c4".into(),
                "/c5".into(),
            ],
        );
        screen.insert_text("/c");
        screen.draw().unwrap();
        let layout = screen.frame();
        let rows: Vec<String> = screen
            .test_buffer()
            .content
            .chunks(20)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        // A short terminal keeps rows for the transcript and the box: the list
        // is capped, and the candidates past it wait for the selection to walk
        // down. The last visible row says so.
        assert_eq!(layout.list.height, 2);
        assert_eq!(rows[layout.list.y as usize].trim_end(), "   /c1");
        assert_eq!(rows[layout.list.y as usize + 1].trim_end(), " ↓ /c2");
        // One blank row, then the prompt: the row above it is the prompt's own
        // and the list does not take it back.
        assert_eq!(rows[layout.prompt.y as usize - 1].trim_end(), "");
        let typed = rows[layout.prompt.y as usize + 1].trim_end();
        assert!(
            typed.starts_with(" │ /c") && typed.ends_with('│'),
            "{typed}"
        );
    }

    #[test]
    fn a_long_candidate_list_stops_at_fifteen_and_marks_the_way() {
        let mut screen = Screen::test_screen(40, 40);
        let commands: Vec<String> = (1..=20).map(|i| format!("/c{i:02}")).collect();
        set_commands(&mut screen, commands);
        screen.insert_text("/c");
        screen.draw().unwrap();
        let layout = screen.frame();
        assert_eq!(layout.list.height, 15);
        let rows: Vec<String> = screen
            .test_buffer()
            .content
            .chunks(40)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        assert_eq!(rows[layout.list.y as usize].trim_end(), "   /c01");
        assert_eq!(rows[layout.list.y as usize + 14].trim_end(), " ↓ /c15");
        // Walking down puts the mark at the bottom and an arrow above it.
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        for _ in 0..20 {
            screen.apply_key(tab);
        }
        assert_eq!(screen.ed.buf, "/c20");
        screen.draw().unwrap();
        let layout = screen.frame();
        let rows: Vec<String> = screen
            .test_buffer()
            .content
            .chunks(40)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        assert_eq!(rows[layout.list.y as usize].trim_end(), " ↑ /c06");
        assert_eq!(rows[layout.list.y as usize + 14].trim_end(), "   /c20");
    }

    #[test]
    fn hint_window_follows_the_selection() {
        let mut screen = Screen::test_screen(20, 14);
        let commands: Vec<String> = (1..=7).map(|i| format!("/c{i}")).collect();
        set_commands(&mut screen, commands);
        screen.insert_text("/c");
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        for _ in 0..7 {
            screen.apply_key(tab);
        }
        assert_eq!(screen.ed.buf, "/c7");
        screen.draw().unwrap();
        let text: Vec<String> = screen
            .test_buffer()
            .content
            .chunks(20)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        let text = text.join("\n");
        assert!(text.contains(" /c7"), "{text}");
        assert!(!text.contains(" /c1"), "{text}");
        assert!(!text.contains(" /c2"), "{text}");
    }

    #[test]
    fn reset_starts_the_transcript_over() {
        let mut screen = Screen::test_screen(40, 12);
        // Collected but not yet laid out: without the reset it would join the
        // new session's first block.
        screen.text("stale paragraph");
        screen.set_menu("Header", vec!["one".into()], false);
        screen.set_status("Thinking…");
        screen.set_queued(&["later".to_string()]);
        screen.reset();
        // The screen above the frame is gone, so the frame stands at the bottom
        // of the terminal again, not where the last block walked it to.
        let size = screen.term.size().unwrap();
        let area = screen.term.area();
        assert_eq!(area.top(), size.height - area.height);
        assert!(screen.menu.is_none());
        assert!(screen.status().is_empty());
        assert!(screen.last.is_none());
        // Nothing is left to lay out: a flush finds an empty stream and writes
        // no block, so the new session's first text has no separator to skip.
        screen.flush();
        assert!(screen.last.is_none());
    }

    #[test]
    fn the_transcript_is_everything_that_scrolled_off() {
        let mut screen = Screen::test_screen(40, 10);
        for i in 0..12 {
            screen.output(&format!("line {i}\n"));
        }
        let transcript = screen.transcript();
        // The screen holds ten rows minus the live region; the rest is history.
        // A row keeps the one cell of margin it was written with.
        assert_eq!(transcript.last().unwrap(), " line 11", "{transcript:?}");
        assert!(
            transcript.iter().any(|row| row == " line 0"),
            "{transcript:?}"
        );
    }

    #[test]
    fn a_thought_arriving_in_chunks_lays_out_like_a_whole_one() {
        let text = "Let me check:\n\n```rust\nlet x = 1;\nlet y = 2;\n```\n\ndone\n";
        // Resume hands the screen the whole thought at once.
        let mut whole = Screen::test_screen(40, 24);
        whole.thought(text);
        whole.flush();
        // A turn hands it one delta at a time, and only the finished lines: a
        // delta with no newline leaves nothing to pass on.
        let mut streamed = Screen::test_screen(40, 24);
        let mut pending = String::new();
        for delta in text.as_bytes().chunks(3) {
            pending.push_str(std::str::from_utf8(delta).unwrap());
            let finished = match pending.rfind('\n') {
                Some(at) => pending.drain(..=at).collect::<String>(),
                None => String::new(),
            };
            streamed.thought(&finished);
        }
        streamed.thought(&pending);
        streamed.flush();
        assert_eq!(streamed.transcript(), whole.transcript());
        // The code is one block: no blank row inside it.
        let rows = streamed.transcript();
        assert!(
            rows.windows(2)
                .all(|pair| !(pair[0].is_empty() && pair[1].is_empty())),
            "{rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("let y = 2;")),
            "{rows:?}"
        );
    }

    /// A block taller than the room above the frame is still in the transcript
    /// in one piece: the viewport shows its tail, and the rows before that are
    /// scrolled off, not lost.
    #[test]
    fn a_block_taller_than_the_room_above_the_frame_loses_nothing() {
        let mut screen = Screen::test_screen(40, 10);
        screen.output("before\n");
        let rows: Vec<Line<'static>> = (1..=6).map(|n| Line::from(format!("row {n}"))).collect();
        screen.insert(rows, Block::Tool);
        let transcript = screen.transcript();
        let kept: Vec<&str> = transcript
            .iter()
            .map(|row| row.trim())
            .filter(|row| !row.is_empty())
            .collect();
        assert_eq!(
            kept,
            ["before", "row 1", "row 2", "row 3", "row 4", "row 5", "row 6"],
            "{transcript:?}"
        );
    }

    #[test]
    fn transcript_writers_do_not_need_a_terminal() {
        let mut screen = Screen::test_screen(40, 10);
        screen.insert(vec![Line::from("tool")], Block::Tool);
        screen.fail("nope");
        screen.output("binary text\n");
        screen.error("red text\n");
        screen.echo_user("user **markdown**");
        screen.flush();
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn alt(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::ALT)
    }

    #[test]
    fn every_editing_binding_touches_the_line_it_names() {
        let mut screen = Screen::test_screen(40, 10);
        screen.insert_text("one two three");
        screen.apply_key(key(KeyCode::Home));
        assert_eq!(screen.ed.cursor, 0);
        screen.apply_key(key(KeyCode::End));
        assert_eq!(screen.ed.cursor, 13);
        screen.apply_key(key(KeyCode::Left));
        assert_eq!(screen.ed.cursor, 12);
        screen.apply_key(key(KeyCode::Right));
        assert_eq!(screen.ed.cursor, 13);
        screen.apply_key(key(KeyCode::Right));
        assert_eq!(screen.ed.cursor, 13, "the end is the end");
        screen.apply_key(ctrl('b'));
        assert_eq!(screen.ed.cursor, 12);
        screen.apply_key(ctrl('f'));
        assert_eq!(screen.ed.cursor, 13);
        screen.apply_key(ctrl('a'));
        assert_eq!(screen.ed.cursor, 0);
        screen.apply_key(ctrl('e'));
        assert_eq!(screen.ed.cursor, 13);
        screen.apply_key(alt(KeyCode::Char('b')));
        assert_eq!(screen.ed.cursor, 8, "a word back from the end");
        screen.apply_key(alt(KeyCode::Char('f')));
        assert_eq!(screen.ed.cursor, 13);
        screen.apply_key(alt(KeyCode::Left));
        assert_eq!(screen.ed.cursor, 8);
        screen.apply_key(alt(KeyCode::Right));
        assert_eq!(screen.ed.cursor, 13);

        // Kills, yanks and transposes, through the same keys readline uses.
        screen.apply_key(ctrl('w'));
        assert_eq!(screen.ed.buf, "one two ");
        screen.apply_key(ctrl('y'));
        assert_eq!(screen.ed.buf, "one two three");
        screen.apply_key(ctrl('u'));
        assert_eq!(screen.ed.buf, "");
        screen.apply_key(ctrl('a'));
        screen.insert_text("alpha beta");
        screen.apply_key(alt(KeyCode::Char('t')));
        assert_eq!(screen.ed.buf, "beta alpha");
        screen.apply_key(ctrl('t'));
        assert_eq!(screen.ed.buf, "beta alpah");
        screen.apply_key(alt(KeyCode::Backspace));
        assert_eq!(screen.ed.buf, "beta ");
        screen.apply_key(alt(KeyCode::Char('d')));
        assert_eq!(screen.ed.buf, "beta ");
        screen.apply_key(ctrl('k'));
        assert_eq!(screen.ed.buf, "beta ");
        screen.apply_key(key(KeyCode::Home));
        screen.apply_key(key(KeyCode::Delete));
        assert_eq!(screen.ed.buf, "eta ");
        screen.apply_key(key(KeyCode::Backspace));
        assert_eq!(screen.ed.buf, "eta ", "nothing before the start");
    }

    #[test]
    fn the_keys_that_leave_the_line_ask_for_what_they_mean() {
        let mut screen = Screen::test_screen(40, 10);
        assert!(matches!(
            screen.apply_key(key(KeyCode::BackTab)),
            Action::Explore
        ));
        // Alt+Q quotes a selection; Ctrl-C still drops the line.
        assert!(matches!(
            screen.apply_key(alt(KeyCode::Char('q'))),
            Action::Quote
        ));
        assert!(matches!(screen.apply_key(ctrl('d')), Action::Eof));
        screen.insert_text("text");
        screen.ed.cursor = 2;
        assert!(matches!(screen.apply_key(ctrl('d')), Action::None));
        assert_eq!(screen.ed.buf, "tet", "with a line, Ctrl-D deletes");
        screen.apply_key(ctrl('c'));
        assert_eq!(screen.ed.buf, "", "Ctrl-C drops what was typed");
        screen.insert_text("a line");
        screen.apply_key(alt(KeyCode::Enter));
        assert_eq!(screen.ed.buf, "a line\n", "Alt-Enter is a new line");
        screen.apply_key(ctrl('j'));
        assert_eq!(screen.ed.buf, "a line\n\n");
        assert!(matches!(
            screen.apply_key(key(KeyCode::Enter)),
            Action::Submit
        ));
        // Submitting is the caller's to finish: the line is taken, not cleared.
        screen.take();
        // A key with no binding is nothing, and does not eat the line.
        screen.insert_text("kept");
        assert!(matches!(
            screen.apply_key(KeyEvent::new(
                KeyCode::Char('x'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )),
            Action::None
        ));
        assert_eq!(screen.ed.buf, "kept");
    }

    #[test]
    fn a_reverse_search_walks_the_history_and_gives_it_back() {
        let mut screen = Screen::test_screen(40, 10);
        // No history: Ctrl-R opens nothing.
        screen.apply_key(ctrl('r'));
        assert!(screen.recall.search.is_none());

        screen.set_history(vec![
            "make build".into(),
            "cargo test".into(),
            "git status".into(),
        ]);
        screen.insert_text("draft");
        screen.apply_key(ctrl('r'));
        assert_eq!(
            screen.search_label().as_deref(),
            Some("reverse-i-search: (type to search)")
        );
        screen.apply_key(key(KeyCode::Char('t')));
        assert_eq!(screen.ed.buf, "git status", "the newest match");
        assert_eq!(
            screen.search_label().as_deref(),
            Some("reverse-i-search: t [1/2]")
        );
        screen.apply_key(ctrl('r'));
        assert_eq!(screen.ed.buf, "cargo test", "the one above it");
        assert_eq!(
            screen.search_label().as_deref(),
            Some("reverse-i-search: t [2/2]")
        );
        screen.apply_key(ctrl('r'));
        assert_eq!(screen.ed.buf, "cargo test", "the oldest match is the last");
        // Backspace empties the query, and the draft comes back.
        screen.apply_key(key(KeyCode::Backspace));
        assert_eq!(screen.ed.buf, "draft");
        assert_eq!(
            screen.search_label().as_deref(),
            Some("reverse-i-search: (type to search)")
        );
        // A query with no match leaves the line where it was.
        screen.apply_key(key(KeyCode::Char('z')));
        assert_eq!(
            screen.search_label().as_deref(),
            Some("reverse-i-search: z (no match)")
        );
        screen.apply_key(key(KeyCode::Esc));
        assert!(screen.recall.search.is_none());
        assert_eq!(screen.ed.buf, "draft", "Esc gives the draft back");

        // Enter keeps the match on the line, unsubmitted.
        screen.apply_key(ctrl('r'));
        screen.apply_key(key(KeyCode::Char('c')));
        assert_eq!(screen.ed.buf, "cargo test");
        assert!(matches!(
            screen.apply_key(key(KeyCode::Enter)),
            Action::None
        ));
        assert!(screen.recall.search.is_none());
        assert_eq!(screen.ed.buf, "cargo test");

        // A key the search does not take ends it and edits the line.
        screen.apply_key(ctrl('r'));
        screen.apply_key(key(KeyCode::Left));
        assert!(screen.recall.search.is_none());
        assert_eq!(screen.ed.cursor, 9);
    }

    #[test]
    fn a_chooser_takes_the_keys_it_owns_and_not_the_others() {
        let mut screen = Screen::test_screen(40, 18);
        screen.set_menu(
            "Pick a session",
            vec!["first".into(), "second".into(), "third".into()],
            false,
        );
        screen.draw().unwrap();
        assert!(matches!(
            screen.apply_key(key(KeyCode::Up)),
            Action::MenuStep(-1)
        ));
        assert!(matches!(
            screen.apply_key(key(KeyCode::Down)),
            Action::MenuStep(1)
        ));
        assert!(matches!(
            screen.apply_key(key(KeyCode::Enter)),
            Action::MenuAccept
        ));
        assert!(matches!(
            screen.apply_key(key(KeyCode::Esc)),
            Action::MenuCancel
        ));
        // The selection clamps at both ends.
        screen.menu_select(99);
        assert_eq!(screen.menu_selected(), 2);
        screen.menu_move(5);
        assert_eq!(screen.menu_selected(), 2);
        screen.menu_move(-5);
        assert_eq!(screen.menu_selected(), 0);

        // With a line typed, Enter submits it rather than accepting the menu.
        screen.insert_text("typed");
        assert!(matches!(
            screen.apply_key(key(KeyCode::Enter)),
            Action::Submit
        ));

        // Closing without committing leaves nothing in the transcript.
        let mut screen = Screen::test_screen(40, 18);
        screen.set_menu("Pick", vec!["row".into()], false);
        screen.draw().unwrap();
        screen.clear_menu(false);
        assert!(screen.menu.is_none());
        assert!(!screen.transcript().iter().any(|row| row.contains("row")));

        // Closing with the rows committed leaves them, without a marker.
        let mut screen = Screen::test_screen(40, 18);
        screen.set_menu("Pick", vec!["kept row".into()], false);
        screen.draw().unwrap();
        screen.clear_menu(true);
        let rows = screen.transcript();
        assert!(rows.iter().any(|row| row.contains("kept row")), "{rows:?}");
        // A menu of no rows is no menu at all.
        screen.set_menu("Empty", Vec::new(), false);
        assert!(screen.menu.is_none());
    }

    #[test]
    fn a_read_that_finds_the_end_is_no_line_and_prints_nothing() {
        // A reader of its own, never the process's stdin: an agent's shell
        // keeps that open, and the read would wait for an end that never comes.
        assert!(line_from(&mut io::empty()).is_none());
        let mut input: &[u8] = b"one\r\ntwo";
        assert_eq!(line_from(&mut input).as_deref(), Some("one"));
        assert_eq!(line_from(&mut input).as_deref(), Some("two"));
        assert!(line_from(&mut input).is_none());
    }

    #[test]
    fn closing_twice_gives_the_terminal_back_once() {
        let mut screen = Screen::test_screen(40, 10);
        screen.close();
        screen.close();
        assert!(screen.restored);
    }

    /// A drag over the transcript takes the cells it crossed, one line per row,
    /// and letting go keeps them for Alt+Q.
    #[test]
    fn a_drag_over_the_transcript_copies_what_it_crossed() {
        let mut screen = Screen::test_screen(40, 10);
        screen.output("first line\nsecond line\n");
        screen.draw().unwrap();
        let top = screen.frame_top();
        let row_of = |screen: &Screen, needle: &str| -> u16 {
            let cells = &screen.test_buffer().content;
            let width = 40usize;
            (0..top)
                .find(|&r| {
                    let at = r as usize * width;
                    row_text(&cells[at..at + width]).contains(needle)
                })
                .unwrap()
        };
        let first = row_of(&screen, "first line");
        let second = row_of(&screen, "second line");
        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        // From the first cell of the first row to the sixth of the second:
        // "first line" whole, and "second" up to the cell under the pointer.
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), PAD, first));
        screen.mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            PAD + 5,
            second,
        ));
        screen.mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            PAD + 5,
            second,
        ));
        assert_eq!(screen.copied(), Some("first line\nsecond"));
        assert_eq!(
            screen.notice.as_deref(),
            Some(
                crate::clip::osc52("first line\nsecond", std::env::var_os("TMUX").is_some())
                    .as_str(),
            ),
            "the terminal gets the selection as OSC 52"
        );
        // The selected cells are painted reversed, the ones past the pointer
        // are not.
        screen.repaint();
        let cell = |x: u16, y: u16| screen.test_buffer().cell((x, y)).unwrap().clone();
        assert!(cell(PAD, first).modifier.contains(Modifier::REVERSED));
        assert!(cell(PAD + 5, second).modifier.contains(Modifier::REVERSED));
        assert!(!cell(PAD + 6, second).modifier.contains(Modifier::REVERSED));
        // A new block moves the transcript: the highlight goes with the
        // selection it belonged to, and the row reads plain again.
        screen.output("third line\n");
        screen.draw().unwrap();
        let cells = &screen.test_buffer().content;
        let plain = (0..top).all(|r| {
            let at = r as usize * 40;
            cells[at..at + 40]
                .iter()
                .all(|cell| !cell.modifier.contains(Modifier::REVERSED))
        });
        assert!(plain, "the highlight outlived its selection");
    }

    /// The same cell pressed again soon after is a double click: it takes the
    /// word under the pointer instead of opening anything, and a third press
    /// takes the whole row.
    #[test]
    fn a_double_click_takes_the_word_and_a_triple_the_line() {
        let mut screen = Screen::test_screen(40, 10);
        screen.output("first line\n");
        screen.draw().unwrap();
        let top = screen.frame_top();
        let mouse = |kind| MouseEvent {
            kind,
            column: PAD + 7,
            row: top - 1,
            modifiers: KeyModifiers::NONE,
        };
        let press = |screen: &mut Screen| {
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left)));
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left)));
        };
        press(&mut screen);
        assert_eq!(screen.copied(), None, "one click is no selection");
        press(&mut screen);
        assert_eq!(screen.copied(), Some("line"));
        press(&mut screen);
        assert_eq!(screen.copied(), Some("first line"));
    }

    /// A double click on a call's row is a selection, not a detail: what the
    /// first click opened closes again.
    #[test]
    fn a_double_click_closes_the_detail_it_opens() {
        let mut screen = Screen::test_screen(40, 24);
        screen.insert_opens(
            vec![Line::from("  ✚ tool")],
            vec![Some(Arc::new(Detail {
                title: "✗ tool".to_string(),
                text: "line 1\n".to_string(),
            }))],
            Block::Tool,
        );
        screen.draw().unwrap();
        let row = find_row(&mut screen, "✚ tool");
        screen.click = None;
        let mouse = |kind| MouseEvent {
            kind,
            column: PAD + 4,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let press = |screen: &mut Screen| {
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left)));
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left)));
        };
        press(&mut screen);
        assert!(screen.detail_open());
        press(&mut screen);
        assert!(!screen.detail_open());
        assert_eq!(screen.copied(), Some("tool"));
    }

    /// A double click in the prompt box takes the word under the pointer, and
    /// a third press its line.
    #[test]
    fn a_double_click_in_the_prompt_box_takes_the_word() {
        let mut screen = Screen::test_screen(40, 10);
        screen.insert_text("hello world");
        screen.draw().unwrap();
        let row = find_row(&mut screen, "hello world");
        let x = PAD + PROMPT_EDGE + PROMPT_PAD as u16;
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let press = |screen: &mut Screen, column: u16| {
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), column));
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), column));
        };
        press(&mut screen, x + 8);
        assert_eq!(screen.copied(), None, "one click is no selection");
        press(&mut screen, x + 8);
        assert_eq!(screen.copied(), Some("world"));
        press(&mut screen, x + 8);
        assert_eq!(screen.copied(), Some("hello world"));
    }

    /// A click is no selection: the cell under the pointer is not copied, and
    /// the clipboard is not touched.
    #[test]
    fn a_click_copies_nothing() {
        let mut screen = Screen::test_screen(40, 10);
        screen.output("first line\n");
        screen.draw().unwrap();
        let top = screen.frame_top();
        let at = |kind| MouseEvent {
            kind,
            column: PAD + 2,
            row: top - 1,
            modifiers: KeyModifiers::NONE,
        };
        screen.mouse(at(MouseEventKind::Down(MouseButton::Left)));
        screen.mouse(at(MouseEventKind::Up(MouseButton::Left)));
        screen.draw().unwrap();
        assert_eq!(screen.copied(), None);
        assert!(screen.drag.is_none());
        let cells = &screen.test_buffer().content;
        assert!(
            cells
                .iter()
                .all(|cell| !cell.modifier.contains(Modifier::REVERSED)),
            "a click left a highlight behind"
        );
    }

    /// What a drag copied belongs to the selection that made it: a new block,
    /// `/new` or a click drops both, so Alt+Q asks the host again.
    #[test]
    fn a_copied_selection_dies_with_its_highlight() {
        let drag = |screen: &mut Screen| {
            screen.output("first line\n");
            screen.draw().unwrap();
            let top = screen.frame_top();
            let mouse = |kind, column| MouseEvent {
                kind,
                column,
                row: top - 1,
                modifiers: KeyModifiers::NONE,
            };
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), PAD));
            screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), PAD + 4));
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), PAD + 4));
            assert_eq!(screen.copied(), Some("first"));
        };
        // A new block: the selection and its text are gone, and the rows it
        // reversed read plain again.
        let mut screen = Screen::test_screen(40, 10);
        drag(&mut screen);
        screen.output("second block\n");
        screen.draw().unwrap();
        assert_eq!(screen.copied(), None);
        assert!(screen.drag.is_none());
        // `/new` starts a session with nothing of the last one to quote.
        let mut screen = Screen::test_screen(40, 10);
        drag(&mut screen);
        screen.reset();
        assert_eq!(screen.copied(), None);
        // A resize: the terminal rewrapped the rows, so neither the highlight
        // nor the text it stood for survives.
        let mut screen = Screen::test_screen(40, 10);
        drag(&mut screen);
        match &mut screen.term {
            Term::Test(term) => term.backend_mut().resize(30, 10),
            Term::Real { .. } => unreachable!(),
        }
        screen.draw().unwrap();
        assert_eq!(screen.copied(), None);
        // A click drops it too.
        let mut screen = Screen::test_screen(40, 10);
        drag(&mut screen);
        let top = screen.frame_top();
        let mouse = |kind| MouseEvent {
            kind,
            column: PAD,
            row: top - 1,
            modifiers: KeyModifiers::NONE,
        };
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left)));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left)));
        assert_eq!(screen.copied(), None);
    }

    /// A drag that ends in the margin selects nothing of that row: the margin
    /// is blank, not a cell of text.
    #[test]
    fn a_drag_into_the_margin_takes_no_cell_of_the_row() {
        let mut screen = Screen::test_screen(40, 10);
        screen.output("first line\nsecond line\n");
        screen.draw().unwrap();
        let top = screen.frame_top();
        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        // From the first row's text down and left into the margin of the
        // second: the first row comes whole, the second holds no cell under
        // the pointer.
        screen.mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            PAD + 3,
            top - 2,
        ));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 0, top - 1));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 0, top - 1));
        assert_eq!(screen.copied(), Some("st line"));
    }

    /// Shift+drag is the host's selection: it drops axe's and starts none of
    /// its own, so Alt+Q asks the terminal instead.
    #[test]
    fn a_shift_drag_leaves_the_selection_to_the_host() {
        let mut screen = Screen::test_screen(40, 10);
        screen.output("first line\n");
        screen.draw().unwrap();
        let top = screen.frame_top();
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row: top - 1,
            modifiers: KeyModifiers::NONE,
        };
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), PAD));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), PAD + 4));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), PAD + 4));
        assert!(screen.copied().is_some());
        let mut shifted = mouse(MouseEventKind::Down(MouseButton::Left), PAD);
        shifted.modifiers = KeyModifiers::SHIFT;
        screen.mouse(shifted);
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), PAD + 4));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), PAD + 4));
        assert_eq!(screen.copied(), None);
        assert!(screen.drag.is_none());
    }

    /// Dropping a selection only marks its rows: they are put back inside the
    /// next paint, never written on their own.
    #[test]
    fn a_dropped_selection_is_restored_by_the_next_paint() {
        let mut screen = Screen::test_screen(40, 10);
        screen.output("first line\n");
        screen.draw().unwrap();
        let top = screen.frame_top();
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row: top - 1,
            modifiers: KeyModifiers::NONE,
        };
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), PAD));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), PAD + 4));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), PAD + 4));
        screen.draw().unwrap();
        let reversed = |screen: &Screen| {
            screen
                .test_buffer()
                .content
                .iter()
                .any(|cell| cell.modifier.contains(Modifier::REVERSED))
        };
        assert!(reversed(&screen));
        screen.drop_selection();
        screen.draw().unwrap();
        assert!(!reversed(&screen));
    }

    /// A drag within a row moves the highlight across the row's cells: what
    /// the last paint reversed outside the new span goes back, and what the
    /// span grew over is taken.
    #[test]
    fn a_drag_within_a_row_moves_the_highlight() {
        let mut screen = Screen::test_screen(40, 10);
        screen.output("first line\n");
        screen.draw().unwrap();
        let row = screen.frame_top() - 1;
        let on = |screen: &Screen, x: u16| {
            screen
                .test_buffer()
                .cell((x, row))
                .is_some_and(|cell| cell.modifier.contains(Modifier::REVERSED))
        };
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), PAD));
        screen.draw().unwrap();
        assert!(on(&screen, PAD), "the anchor cell is reversed");
        assert!(!on(&screen, PAD + 2));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), PAD + 2));
        screen.draw().unwrap();
        assert!(on(&screen, PAD), "the span covers from the anchor");
        assert!(on(&screen, PAD + 2), "and grew to the pointer");
        assert!(!on(&screen, PAD + 3));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), PAD + 2));
        assert_eq!(screen.copied(), Some("fir"));
    }

    /// A frame that grows takes rows from the viewport, not from the
    /// transcript: the selection still covers the text it was made on.
    #[test]
    fn a_growing_frame_keeps_the_selection_on_its_text() {
        let mut screen = Screen::test_screen(40, 24);
        screen.output("first line\n");
        screen.draw().unwrap();
        let top = screen.frame_top();
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row: top - 1,
            modifiers: KeyModifiers::NONE,
        };
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), PAD));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), PAD + 4));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), PAD + 4));
        screen.draw().unwrap();
        assert_eq!(screen.copied(), Some("first"));
        // A prompt that wraps grows the frame, so the viewport has fewer rows:
        // the selected row is still the row the drag was made on.
        screen.insert_text("one\ntwo\nthree\nfour");
        screen.draw().unwrap();
        assert_eq!(screen.copied(), Some("first"));
        let reversed = screen
            .test_buffer()
            .content
            .iter()
            .filter(|cell| cell.modifier.contains(Modifier::REVERSED))
            .count();
        assert!(reversed >= 5, "the five cells are still reversed");
    }

    /// A click on a row that carries more opens it in place, under the row it
    /// came from, and Esc puts it away again.
    #[test]
    fn a_click_opens_the_whole_text_under_its_row() {
        let mut screen = Screen::test_screen(40, 24);
        let detail = Detail {
            title: "✗ tool".to_string(),
            text: (1..=5).map(|i| format!("line {i}\n")).collect(),
        };
        screen.insert_opens(
            vec![Line::from("  ✚ tool ✗")],
            vec![Some(Arc::new(detail))],
            Block::Tool,
        );
        screen.draw().unwrap();
        let row = find_row(&mut screen, "✚ tool");
        click(&mut screen, row, PAD);
        assert!(screen.detail_open());
        // The whole text is in the transcript now, in the rows after the call.
        let rows = screen.transcript();
        assert!(rows.iter().any(|row| row.contains("line 1")), "{rows:?}");
        assert!(rows.iter().any(|row| row.contains("line 5")), "{rows:?}");
        let at = rows.iter().position(|row| row.contains("✚ tool")).unwrap();
        assert!(rows[at + 1].contains("✗ tool"), "{rows:?}");
        assert!(rows[at + 2].contains("line 1"), "{rows:?}");
        // A second click on the row puts it away again, and the transcript is
        // what it was.
        let row = find_row(&mut screen, "✚ tool");
        click(&mut screen, row, PAD);
        assert!(!screen.detail_open());
        let rows = screen.transcript();
        assert!(!rows.iter().any(|row| row.contains("line 1")), "{rows:?}");
        // Esc closes an open one too.
        let row = find_row(&mut screen, "✚ tool");
        click(&mut screen, row, PAD);
        assert!(screen.detail_open());
        screen.apply_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!screen.detail_open());
    }

    /// A click on a row with nothing behind it opens nothing.
    #[test]
    fn a_click_on_a_plain_row_opens_nothing() {
        let mut screen = Screen::test_screen(40, 24);
        screen.output("plain line\n");
        screen.draw().unwrap();
        let row = find_row(&mut screen, "plain line");
        click(&mut screen, row, PAD);
        assert!(!screen.detail_open());
    }

    /// A detail open in place scrolls with the transcript it is part of, and a
    /// width change lays it out again rather than putting it away.
    #[test]
    fn a_detail_lives_in_the_transcript_it_was_opened_in() {
        let mut screen = Screen::test_screen(40, 24);
        screen.insert_opens(
            vec![Line::from("  ✚ tool")],
            vec![Some(Arc::new(Detail {
                title: "✗ tool".to_string(),
                text: "a long line that wraps at forty cells and then some\n".to_string(),
            }))],
            Block::Tool,
        );
        screen.draw().unwrap();
        let row = find_row(&mut screen, "✚ tool");
        click(&mut screen, row, PAD);
        assert!(screen.detail_open());
        let wide = screen.transcript().len();
        match &mut screen.term {
            Term::Test(term) => term.backend_mut().resize(20, 24),
            Term::Real { .. } => unreachable!(),
        }
        screen.invalidate();
        screen.draw().unwrap();
        assert!(screen.detail_open(), "the detail is not the terminal's");
        let narrow = screen.transcript();
        assert!(narrow.len() > wide, "{narrow:?}");
        assert!(
            narrow.iter().any(|row| row.contains("a long")),
            "{narrow:?}"
        );
    }

    /// The wheel scrolls the transcript axe holds, and the status row says how
    /// far back the viewport is; typing brings the tail back.
    #[test]
    fn the_wheel_scrolls_the_transcript_axe_holds() {
        let mut screen = Screen::test_screen(40, 10);
        for i in 1..=30 {
            screen.output(&format!("row {i}\n"));
        }
        screen.draw().unwrap();
        let shown = |screen: &Screen| -> String {
            screen
                .test_buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect()
        };
        let before = shown(&screen);
        assert!(before.contains("row 30"), "{before}");
        screen.mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        screen.draw().unwrap();
        let after = shown(&screen);
        assert_ne!(before, after);
        assert!(
            after.contains("↑ 3"),
            "the status says how far back: {after}"
        );
        // Twelve rows back: the newest row is off screen and the older ones are
        // in its place.
        for _ in 0..11 {
            screen.mouse(MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            });
        }
        screen.draw().unwrap();
        let back = shown(&screen);
        assert!(!back.contains("row 30"), "{back}");
        assert!(back.contains("row 11"), "{back}");
        // Typing takes the viewport to the tail.
        screen.insert_text("x");
        screen.draw().unwrap();
        let typed = shown(&screen);
        assert!(typed.contains("row 30"), "{typed}");
        assert!(!typed.contains('↑'), "{typed}");
    }

    /// The keyboard reaches the same history the wheel does: a page at a time,
    /// and a row at a time with Alt.
    #[test]
    fn the_keys_scroll_the_transcript_too() {
        let mut screen = Screen::test_screen(40, 10);
        for i in 1..=40 {
            screen.output(&format!("row {i}\n"));
        }
        screen.draw().unwrap();
        let shown = |screen: &Screen| -> String {
            screen
                .test_buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect()
        };
        screen.apply_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        screen.draw().unwrap();
        assert!(shown(&screen).contains("↑ 8"), "{}", shown(&screen));
        screen.apply_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        screen.apply_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        screen.draw().unwrap();
        assert!(shown(&screen).contains("row 40"), "{}", shown(&screen));
        screen.apply_key(alt(KeyCode::Up));
        screen.draw().unwrap();
        assert!(shown(&screen).contains("↑ 1"), "{}", shown(&screen));
        screen.apply_key(alt(KeyCode::Down));
        screen.draw().unwrap();
        assert!(shown(&screen).contains("row 40"), "{}", shown(&screen));
    }

    /// A viewport scrolled back holds the rows it shows while text arrives: it
    /// is not pushed up, the row above the box counts what came in, and
    /// Ctrl+End takes the viewport down to the tail.
    #[test]
    fn a_scrolled_view_holds_still_and_counts_what_arrived() {
        let mut screen = Screen::test_screen(40, 10);
        for i in 1..=30 {
            screen.output(&format!("row {i}\n"));
        }
        screen.draw().unwrap();
        let shown = |screen: &Screen| -> String {
            screen
                .test_buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect()
        };
        for _ in 0..2 {
            screen.mouse(MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            });
        }
        screen.draw().unwrap();
        let (_, start, _) = screen.viewport().unwrap();
        let before = shown(&screen);
        assert!(before.contains("↑ 6"), "{before}");
        assert!(!before.contains("Ctrl+End"), "{before}");
        // Two rows arrive while the viewport is held back: the first row it
        // shows stays the same one, and the count sits over the box.
        let had = screen.rows.len();
        screen.output("row 31\nrow 32\n");
        screen.draw().unwrap();
        assert_eq!(screen.viewport().unwrap().1, start);
        let added = screen.rows.len() - had;
        let after = shown(&screen);
        assert!(
            after.contains(&format!("↓ {added} new · Ctrl+End")),
            "{after}"
        );
        assert!(!after.contains("row 32"), "{after}");
        // Scrolling down to the tail is the same as coming down by key.
        for _ in 0..4 {
            screen.mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            });
        }
        screen.draw().unwrap();
        let tail = shown(&screen);
        assert!(tail.contains("row 32"), "{tail}");
        assert!(!tail.contains("new"), "{tail}");
        // Back up again, one more row arrives, and Ctrl+End takes the viewport
        // down to the tail and puts the count away.
        screen.apply_key(alt(KeyCode::Up));
        screen.output("row 33\n");
        screen.draw().unwrap();
        let held = shown(&screen);
        assert!(held.contains("new · Ctrl+End"), "{held}");
        screen.apply_key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL));
        screen.draw().unwrap();
        let tail = shown(&screen);
        assert!(tail.contains("row 33"), "{tail}");
        assert!(!tail.contains("new"), "{tail}");
        assert!(!tail.contains('↑'), "{tail}");
    }

    /// A refold puts the rows back without counting them as arrived: closing a
    /// detail with Esc or rewrapping the transcript by a resize while scrolled
    /// back leaves the count alone, and only rows written after it count.
    #[test]
    fn a_refold_while_scrolled_back_counts_nothing() {
        let mut screen = Screen::test_screen(40, 24);
        screen.insert_opens(
            vec![Line::from("  ✚ tool")],
            vec![Some(Arc::new(Detail {
                title: "✗ tool".to_string(),
                text: "detail text\n".to_string(),
            }))],
            Block::Tool,
        );
        screen.draw().unwrap();
        let row = find_row(&mut screen, "✚ tool");
        click(&mut screen, row, PAD);
        assert!(screen.detail_open());
        for i in 1..=30 {
            screen.output(&format!("row {i}\n"));
        }
        screen.draw().unwrap();
        screen.apply_key(alt(KeyCode::Up));
        screen.draw().unwrap();
        assert_eq!(screen.unseen, 0);
        // Esc closes the detail: the rows come back, none of them is news.
        screen.apply_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        screen.draw().unwrap();
        assert!(!screen.detail_open());
        assert_eq!(screen.unseen, 0);
        // A resize rewraps the transcript: still nothing arrived.
        match &mut screen.term {
            Term::Test(term) => term.backend_mut().resize(20, 24),
            Term::Real { .. } => unreachable!(),
        }
        screen.invalidate();
        screen.draw().unwrap();
        assert_eq!(screen.unseen, 0);
        // Text written after the refold is what counts.
        let had = screen.rows.len();
        screen.output("row 31\n");
        screen.draw().unwrap();
        let added = screen.rows.len() - had;
        assert_eq!(screen.unseen, added);
    }

    /// A wheel at the tail of a transcript that fits is no step: nothing is
    /// held back, so rows that arrive later are followed.
    #[test]
    fn the_wheel_at_the_tail_of_a_short_transcript_does_nothing() {
        let mut screen = Screen::test_screen(40, 10);
        screen.output("row 1\n");
        screen.draw().unwrap();
        screen.mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        screen.draw().unwrap();
        assert_eq!(screen.view, 0);
        assert_eq!(screen.unseen, 0);
        screen.output("row 2\n");
        screen.draw().unwrap();
        assert_eq!(screen.unseen, 0);
        let shown = &screen
            .test_buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(shown.contains("row 2"), "{shown}");
    }

    /// A refold and a row arriving before the next paint are one fold: the row
    /// the transcript already had is not counted, and the row that arrived is.
    #[test]
    fn a_refold_and_an_arrival_in_one_batch_counts_only_the_arrival() {
        let mut screen = Screen::test_screen(40, 24);
        for i in 1..=30 {
            screen.output(&format!("row {i}\n"));
        }
        screen.draw().unwrap();
        screen.apply_key(alt(KeyCode::Up));
        screen.draw().unwrap();
        assert_eq!(screen.unseen, 0);
        let old = screen.log.len();
        // A detail opening refolds the transcript; a row lands before the next
        // paint, so both are folded back in together.
        screen.expanded = Some(0);
        screen.refold();
        screen.output("row 31\n");
        screen.draw().unwrap();
        let fresh = screen.rows.iter().filter(|row| row.item >= old).count();
        assert!(fresh > 0, "{:?}", screen.rows.len());
        assert_eq!(screen.unseen, fresh);
    }

    /// The row of a 40-cell screen that says `needle`, as the click sees it.
    fn find_row(screen: &mut Screen, needle: &str) -> u16 {
        let width = screen.term.size().unwrap().width as usize;
        let cells = screen.test_buffer().content.clone();
        (0..cells.len() / width)
            .find(|&row| {
                let at = row * width;
                row_text(&cells[at..at + width]).contains(needle)
            })
            .map(|row| row as u16)
            .unwrap_or_else(|| panic!("{needle} is not on screen"))
    }

    /// A click at a cell: down and up in the same one, long after the last —
    /// no second press of a double click.
    fn click(screen: &mut Screen, row: u16, column: u16) {
        screen.click = None;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            screen.mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            });
        }
        screen.draw().unwrap();
    }

    /// A click in the frame is no selection, and a drag that starts there
    /// selects nothing: the row above the frame's top is the prompt box's
    /// outline, no cell of the line.
    #[test]
    fn a_drag_in_the_frame_selects_nothing() {
        let mut screen = Screen::test_screen(40, 10);
        screen.output("transcript\n");
        screen.draw().unwrap();
        let top = screen.frame_top();
        let mouse = |kind| MouseEvent {
            kind,
            column: PAD,
            row: top + 1,
            modifiers: KeyModifiers::NONE,
        };
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left)));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left)));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left)));
        assert_eq!(screen.copied(), None);
        assert!(screen.drag.is_none());
        assert!(screen.pdrag.is_none());
    }

    /// The prompt box is the line being typed: a drag over it selects, the
    /// covered cells reverse, and the release copies what the span holds.
    #[test]
    fn a_drag_in_the_prompt_box_selects_the_line() {
        let mut screen = Screen::test_screen(40, 10);
        screen.insert_text("hello world");
        screen.draw().unwrap();
        let row = find_row(&mut screen, "hello world");
        let x = PAD + PROMPT_EDGE + PROMPT_PAD as u16;
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), x + 5));
        screen.draw().unwrap();
        // The covered cells are reversed, the ones past the pointer are not:
        // the drag takes the char under the pointer, as the transcript's does.
        let cell = |screen: &Screen, x: u16| screen.test_buffer().cell((x, row)).unwrap().clone();
        assert!(cell(&screen, x).modifier.contains(Modifier::REVERSED));
        assert!(cell(&screen, x + 5).modifier.contains(Modifier::REVERSED));
        assert!(!cell(&screen, x + 6).modifier.contains(Modifier::REVERSED));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), x + 5));
        assert_eq!(screen.copied(), Some("hello "));
        // The terminal itself gets the selection too, as an OSC 52 escape
        // queued for the next repaint.
        assert_eq!(
            screen.notice.as_deref(),
            Some(crate::clip::osc52("hello ", std::env::var_os("TMUX").is_some()).as_str(),)
        );
        // The highlight stays until the mouse or an edit takes it, as the
        // transcript's does.
        screen.draw().unwrap();
        assert!(cell(&screen, x + 5).modifier.contains(Modifier::REVERSED));
        // A head past the row's last cell is the row's end, no char of a row
        // that is not there: the whole line, and nothing past it.
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), x + 20));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), x + 20));
        assert_eq!(screen.copied(), Some("hello world"));
    }

    /// A drag that crosses the box's rows takes the wrap with it: the span is
    /// chars, so the row boundary is the buffer's own line break or wrap.
    #[test]
    fn a_drag_across_the_box_rows_takes_the_wrap_too() {
        let mut screen = Screen::test_screen(40, 10);
        // Thirty-four cells fit a row at this width; the rest wraps.
        screen.insert_text(&format!("{}-tail", "x".repeat(34)));
        screen.draw().unwrap();
        let first = find_row(&mut screen, "xxxx");
        let second = find_row(&mut screen, "-tail");
        let x = PAD + PROMPT_EDGE + PROMPT_PAD as u16;
        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, first));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), x, second));
        screen.draw().unwrap();
        let cell =
            |screen: &Screen, x: u16, y: u16| screen.test_buffer().cell((x, y)).unwrap().clone();
        assert!(cell(&screen, x, first)
            .modifier
            .contains(Modifier::REVERSED));
        assert!(cell(&screen, x, second)
            .modifier
            .contains(Modifier::REVERSED));
        assert!(!cell(&screen, x + 1, second)
            .modifier
            .contains(Modifier::REVERSED));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, second));
        assert_eq!(
            screen.copied(),
            Some(format!("{}-", "x".repeat(34)).as_str())
        );
    }

    /// The box scrolls from the bottom up around the cursor, and the mouse
    /// reads the rows it shows, not the rows the buffer begins with.
    #[test]
    fn a_drag_in_a_scrolled_box_reads_the_rows_it_shows() {
        let mut screen = Screen::test_screen(40, 10);
        screen.insert_text("one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine");
        screen.draw().unwrap();
        // The box shows the last rows: the cursor is on `nine`.
        let row = find_row(&mut screen, "nine");
        let x = PAD + PROMPT_EDGE + PROMPT_PAD as u16;
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), x + 2));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), x + 2));
        assert_eq!(screen.copied(), Some("nin"));
    }

    /// A click in the box is no selection: the cursor goes where it landed,
    /// and typing goes in there.
    #[test]
    fn a_click_in_the_prompt_box_moves_the_cursor() {
        let mut screen = Screen::test_screen(40, 10);
        screen.insert_text("hello world");
        screen.draw().unwrap();
        let row = find_row(&mut screen, "hello world");
        let x = PAD + PROMPT_EDGE + PROMPT_PAD as u16;
        click(&mut screen, row, x + 6);
        assert_eq!(screen.ed.cursor, 6);
        screen.insert_char('X');
        assert_eq!(screen.ed.buf, "hello Xworld");
        assert!(screen.pdrag.is_none());
    }

    /// A break ends its row: a click past the row's last char puts the cursor
    /// on the break — where that cell renders — and an empty row's click is
    /// the break that ends it, not the row after's first char.
    #[test]
    fn a_click_at_a_row_end_lands_on_the_break() {
        let mut screen = Screen::test_screen(40, 10);
        screen.insert_text("ab\ncde");
        screen.draw().unwrap();
        let row = find_row(&mut screen, "ab");
        let x = PAD + PROMPT_EDGE + PROMPT_PAD as u16;
        click(&mut screen, row, x + 2);
        assert_eq!(screen.ed.cursor, 2, "the break, not `c`");
        let mut screen = Screen::test_screen(40, 10);
        screen.insert_text("a\n\nb");
        screen.draw().unwrap();
        // The empty row between two breaks is the row above `b`.
        let b_row = find_row(&mut screen, "b");
        click(&mut screen, b_row - 1, x);
        assert_eq!(screen.ed.cursor, 2);
    }

    /// A drag covers the chars its cells cross, whichever way it went: up from
    /// `c` to `b` takes what down from `b` to `c` does.
    #[test]
    fn a_drag_covers_the_same_chars_whichever_way_it_went() {
        let mut screen = Screen::test_screen(40, 10);
        screen.insert_text("ab\ncde");
        screen.draw().unwrap();
        let first = find_row(&mut screen, "ab");
        let second = find_row(&mut screen, "cde");
        let x = PAD + PROMPT_EDGE + PROMPT_PAD as u16;
        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, second));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), x + 1, first));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), x + 1, first));
        assert_eq!(screen.copied(), Some("b\nc"));
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x + 1, first));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), x, second));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, second));
        assert_eq!(
            screen.copied(),
            Some("b\nc"),
            "the other way round is the same"
        );
    }

    /// The box's outline and padding are no cell of the line: a press there
    /// selects nothing and moves no cursor.
    #[test]
    fn a_press_on_the_box_frame_is_no_cell_of_the_line() {
        let mut screen = Screen::test_screen(40, 10);
        screen.insert_text("hello world");
        screen.draw().unwrap();
        let row = find_row(&mut screen, "hello world");
        click(&mut screen, row, PAD);
        assert_eq!(screen.ed.cursor, 11, "the cursor is where typing left it");
        assert!(screen.pdrag.is_none());
        assert_eq!(screen.copied(), None);
    }

    /// The span is char indices, so it rides along a rewrap: a narrower
    /// terminal re-lays the rows out and the selection still covers its chars.
    #[test]
    fn a_prompt_selection_rides_along_a_rewrap() {
        let mut screen = Screen::test_screen(40, 10);
        screen.insert_text("hello world");
        screen.draw().unwrap();
        let row = find_row(&mut screen, "hello world");
        let x = PAD + PROMPT_EDGE + PROMPT_PAD as u16;
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), x + 5));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), x + 5));
        assert_eq!(screen.copied(), Some("hello "));
        screen.term.resize(ratatui::layout::Rect::new(0, 0, 16, 10));
        screen.draw().unwrap();
        assert!(screen.pdrag.is_some(), "a rewrap is no edit");
        // The line now wraps, and the selection covers the same chars on the
        // row it lands on.
        let row = find_row(&mut screen, "hello");
        let cell = |screen: &Screen, x: u16| screen.test_buffer().cell((x, row)).unwrap().clone();
        assert!(cell(&screen, x + 5).modifier.contains(Modifier::REVERSED));
        assert!(!cell(&screen, x + 6).modifier.contains(Modifier::REVERSED));
    }

    /// Queued escapes go out together, in the order they were queued: a copy's
    /// OSC 52 does not eat a turn's notification.
    #[test]
    fn queued_escapes_go_out_in_the_order_they_came() {
        let mut screen = Screen::test_screen(40, 10);
        screen.notify("\x07".into());
        screen.notify("\x1b]52;c;YQ==\x07".into());
        assert_eq!(screen.notice.as_deref(), Some("\x07\x1b]52;c;YQ==\x07"));
    }

    /// An edit rewraps the rows, so it takes the selection with it: nothing
    /// stays reversed over text that moved.
    #[test]
    fn an_edit_takes_the_prompt_selection_with_it() {
        let mut screen = Screen::test_screen(40, 10);
        screen.insert_text("hello world");
        screen.draw().unwrap();
        let row = find_row(&mut screen, "hello world");
        let x = PAD + PROMPT_EDGE + PROMPT_PAD as u16;
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), x + 5));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), x + 5));
        assert!(screen.pdrag.is_some());
        screen.insert_char('!');
        screen.draw().unwrap();
        assert!(screen.pdrag.is_none(), "the line changed under the span");
        let reversed = (0..40).any(|column| {
            screen
                .test_buffer()
                .cell((column, row))
                .is_some_and(|cell| cell.modifier.contains(Modifier::REVERSED))
        });
        assert!(!reversed, "the highlight outlived its selection");
    }

    /// The box's cells and the buffer's chars map both ways, as the layout
    /// wraps them: a break ends its row, a wrap starts the next, and a char
    /// past a row's last cell is the next row's first.
    #[test]
    fn the_box_maps_its_cells_to_the_buffer_and_back() {
        let buf = "ab\ncde";
        let map = prompt_map(buf, 10);
        let len = buf.chars().count();
        // A cell that covers a char is that char's start.
        assert_eq!(prompt_boundary(&map, len, 0, 0), (0, true));
        assert_eq!(prompt_boundary(&map, len, 0, 1), (1, true));
        assert_eq!(prompt_boundary(&map, len, 1, 0), (3, true));
        assert_eq!(prompt_boundary(&map, len, 1, 2), (5, true));
        // Past a row's last cell is the row's end — the break that ends it,
        // not the next row's first char, which renders on the next row.
        assert_eq!(prompt_boundary(&map, len, 0, 2), (2, false));
        assert_eq!(prompt_boundary(&map, len, 0, 9), (2, false));
        assert_eq!(prompt_boundary(&map, len, 1, 9), (len, false));
        assert_eq!(
            prompt_boundary(&map, len, 7, 0),
            (len, false),
            "a row that is not there"
        );
        // A row a wrap ends: the cell past the width is the next row's first
        // char, and an empty row's end is the break that ends it.
        let wrapped = "aaa bbb ccc";
        let map = prompt_map(wrapped, 7);
        assert_eq!(prompt_boundary(&map, 11, 0, 7), (7, false));
        let map = prompt_map("a\n\nb", 10);
        assert_eq!(prompt_boundary(&map, 4, 1, 0), (2, false));
        // Where a char index lands, and the cells a span of chars covers:
        // `b`, the break and `c` — the ends cut, nothing between.
        let map = prompt_map(buf, 10);
        assert_eq!(prompt_pos(&map, 1), (0, 1));
        assert_eq!(prompt_pos(&map, 4), (1, 1));
        assert_eq!(prompt_span(&map, 1, 4), vec![(0, 1, 2), (1, 0, 1)]);
        assert_eq!(prompt_span(&map, 0, len), vec![(0, 0, 2), (1, 0, 3)]);
        // A span that ends at a break covers its row whole and the row after
        // not at all: the break renders on no cell.
        assert_eq!(prompt_span(&map, 0, 2), vec![(0, 0, 2)]);
    }

    /// The walk the mouse reads agrees with the layout the box draws, wraps
    /// and breaks and control chars alike.
    #[test]
    fn the_box_maps_the_same_rows_the_layout_draws() {
        for (buf, width) in [
            ("alpha beta\ngamma\tword 日本", 11),
            ("one two three four five six", 7),
            ("a\n\nb", 10),
            ("日本語のテキスト", 5),
            ("", 10),
        ] {
            let (rows, _) = prompt_layout(buf, 0, width);
            let map = prompt_map(buf, width);
            assert_eq!(map.breaks.len(), rows.len(), "{buf:?} at {width}");
            let mut by_row: Vec<String> = vec![String::new(); rows.len()];
            for c in &map.chars {
                let ch = buf.chars().nth(c.index).unwrap();
                if ch == '\t' {
                    by_row[c.row].extend(std::iter::repeat_n(' ', c.cells));
                } else {
                    by_row[c.row].push(if ch.is_control() { ' ' } else { ch });
                }
            }
            assert_eq!(by_row, rows, "{buf:?} at {width}");
        }
    }

    #[test]
    fn a_selection_reverses_only_the_columns_it_covers() {
        let line = Line::from("abcdef");
        let reversed = reverse_cols(&line, 1, 3);
        let text: String = reversed
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(text, "abcdef");
        // The reversed run is the middle, and the two ends keep the style they
        // had.
        let runs: Vec<(String, bool)> = reversed
            .spans
            .iter()
            .map(|span| {
                (
                    span.content.to_string(),
                    span.style.add_modifier.contains(Modifier::REVERSED),
                )
            })
            .collect();
        assert_eq!(
            runs,
            vec![
                ("a".to_string(), false),
                ("bcd".to_string(), true),
                ("ef".to_string(), false),
            ]
        );
        // Reading the same columns out of the row gives the same characters.
        assert_eq!(slice_cols(&line, 1, 3), "bcd");
        assert_eq!(slice_cols(&line, 0, usize::MAX), "abcdef");
        // A wide glyph cannot be split: a selection that reaches either of
        // its cells takes the whole glyph, so the reversed run reads whole.
        let wide = Line::from("今日x");
        let runs: Vec<(String, bool)> = reverse_cols(&wide, 1, 2)
            .spans
            .iter()
            .map(|span| {
                (
                    span.content.to_string(),
                    span.style.add_modifier.contains(Modifier::REVERSED),
                )
            })
            .collect();
        assert_eq!(
            runs,
            vec![("今日".to_string(), true), ("x".to_string(), false)]
        );
        assert_eq!(slice_cols(&wide, 1, 2), "今日");
    }
}
