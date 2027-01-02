//! The terminal's line loop: the input thread, the prompt's keys, the
//! chooser, and the queue the frame draws while a turn runs. What a line means
//! is the session's business; this module produces lines and asks
//! `ui::Screen::repaint` to paint — only `ui` draws.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEventKind};

use crate::http;
use crate::render::{Detail, Row};
use crate::turn::Queue;
use crate::ui;

/// What the prompt yielded: a line, or a mode toggle that is not one.
pub(crate) enum Input {
    /// The committed line.
    Line(String),
    /// A chooser's filter: taken without committing it, so it makes no
    /// transcript block and no history step.
    Query(String),
    /// Shift+Tab: explore mode, handled without touching the history.
    Explore,
    /// Enter on a chooser: the selected row.
    Menu(usize),
    /// Delete on a chooser: the caller deletes the selected row.
    Delete,
    /// Esc on a chooser.
    Cancel,
    /// Ctrl-C: the prompt settled a line and dropped it. The line itself is on
    /// the screen (`Screen::take_dropped`) for the caller that owns the session
    /// to write; it was never submitted, so it makes no transcript block.
    Dropped,
    /// A `[bg]` note the prompt found waiting: a turn starts from it.
    Note(String),
}

/// Events from the two producers that never draw: keys, and the turn.
pub(crate) enum Event {
    Key(ratatui::crossterm::event::KeyEvent),
    /// The mouse: only a drag over the transcript means anything to axe.
    Mouse(ratatui::crossterm::event::MouseEvent),
    /// Bracketed paste: inserted at the cursor, never submitted on its own.
    Paste(String),
    /// Transcript text: finished model lines, already spaced.
    Printed(String),
    /// One tool call and its outcome, as styled rows: what a click on each row
    /// opens, and the failure's own line with what a click on it opens.
    Echo {
        rows: Vec<Row>,
        opens: Vec<Option<Arc<Detail>>>,
        error: Option<String>,
        full: Option<Arc<Detail>>,
    },
    /// A transient label for the pending row: what the harness is doing.
    Status(String),
    /// The round is not a whole answer: a provider cut or a stream that died.
    /// The harness's own line, under the text it is about.
    Cut(String),
    /// Streamed reasoning, before any answer text.
    Thought(String),
    /// A line typed during the turn that the turn has just taken into its
    /// history: the transcript shows it where the model saw it.
    User(String),
    /// The turn took a mode switch at a round boundary, and what the servers
    /// said as they restarted under it.
    Mode(crate::tools::Mode, Vec<String>),
    /// The terminal changed size; the live region must repaint.
    Resize,
    Done(Result<crate::turn::Ended, String>),
    Eof,
}

/// How long the input thread waits for a key before it looks at the flag that
/// stops it. A key ends the wait at once; this only bounds how often an idle
/// axe wakes.
const INPUT_POLL: Duration = Duration::from_millis(50);

/// Whether the input thread has ended. The `Eof` event says so once, but a
/// turn can consume it; the flag is what a line loop reads afterwards.
pub(crate) type Ended = Arc<AtomicBool>;

/// The key thread, ending without an `Eof` once `stop` is set: first-run setup
/// takes the terminal before the startup's own questions read stdin, and a
/// reader left behind would take their answers; the session's own thread is
/// stopped the same way before the screen closes, or it would eat the shell's
/// keys after axe is gone.
pub(crate) fn spawn_keys(
    tx: Sender<Event>,
    stop: Arc<AtomicBool>,
) -> (Ended, thread::JoinHandle<()>) {
    let ended: Ended = Arc::new(AtomicBool::new(false));
    let flag = ended.clone();
    let handle = thread::spawn(move || {
        use ratatui::crossterm::event::{poll, read, Event as TermEvent};
        loop {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            // A bounded poll, not a bare `read`: the flag above is only read
            // between events, so an idle input thread has to wake to see it.
            match poll(INPUT_POLL) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => break,
            }
            match read() {
                // Key releases (kitty protocol) are not new input.
                Ok(TermEvent::Key(key)) if key.kind == KeyEventKind::Press => {
                    if tx.send(Event::Key(key)).is_err() {
                        return;
                    }
                }
                Ok(TermEvent::Paste(text)) if !text.is_empty() => {
                    if tx.send(Event::Paste(text)).is_err() {
                        return;
                    }
                }
                Ok(TermEvent::Resize(_, _)) => {
                    if tx.send(Event::Resize).is_err() {
                        return;
                    }
                }
                Ok(TermEvent::Mouse(mouse)) => {
                    if tx.send(Event::Mouse(mouse)).is_err() {
                        return;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        flag.store(true, Ordering::SeqCst);
        let _ = tx.send(Event::Eof);
    });
    (ended, handle)
}

/// A line submitted mid-turn, waiting for the round boundary that lets it join
/// the turn. `turn` says the model will read it, which is what Up can take
/// back; a command waits for the turn's end instead and never enters the turn's
/// own queue.
pub(crate) struct Pending {
    pub(crate) line: String,
    pub(crate) turn: bool,
}

/// The queue as the frame draws it: the waiting lines, oldest first.
pub(crate) fn show_queue(screen: &mut ui::Screen, queue: &[Pending]) {
    let lines: Vec<String> = queue.iter().map(|entry| entry.line.clone()).collect();
    screen.set_queued(&lines);
}

/// What Up takes back: the command lines, which never went to the turn, and the
/// lines the turn has not drained yet — draining its queue here is what makes
/// them unsent. The rest were read, and only their echo is borrowed: the count
/// comes back for the caller to swallow.
pub(crate) fn take_back(queue: &Queue, queued: &[Pending]) -> (Vec<String>, usize) {
    let unsent = queue
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .drain(..)
        .count();
    let waiting = queued.iter().filter(|entry| entry.turn).count();
    let read = waiting.saturating_sub(unsent);
    let mut kept = Vec::new();
    let mut seen = 0;
    for entry in queued {
        if !entry.turn {
            kept.push(entry.line.clone());
            continue;
        }
        seen += 1;
        if seen > read {
            kept.push(entry.line.clone());
        }
    }
    (kept, read)
}

/// Put waiting lines back on the prompt, above whatever was typed: they came
/// first, so the turn would have read them first.
pub(crate) fn recall_lines(screen: &mut ui::Screen, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    let mut text = lines.join("\n");
    if !screen.is_empty() {
        let typed = screen.take();
        text.push('\n');
        text.push_str(&typed);
    }
    screen.insert_text(&text);
}

/// How often the idle prompt looks for work that finished off the UI thread.
pub(crate) const IDLE: Duration = Duration::from_millis(100);

/// Wait for work another thread is doing while the prompt stays live: keys are
/// folded into the line, Esc asks first and stops on the second press, Shift+Tab
/// flips the mode the prompt shows, and the loop ends when the work is finished. What the thread joined to comes back with the one line
/// typed while it ran — a panic is `None`, and the caller names it.
///
/// `!cmd` and `/compact` wait the same way, which is why this is one function:
/// both keep a line typed while they run.
pub(crate) fn pump<T>(
    screen: &mut ui::Screen,
    rx: &Receiver<Event>,
    cancel: &http::Cancel,
    handle: thread::ScopedJoinHandle<'_, T>,
    shown: &mut Shown,
    ended: &mut bool,
) -> (Option<T>, Option<String>) {
    let mut queued: Option<String> = None;
    // The same offer the prompt makes during a turn: one ESC asks, any other
    // key withdraws it, the second ESC stops the work.
    let mut armed = false;
    let mut pending: Option<Event> = None;
    loop {
        crate::signals::exit_if_requested();
        let received = match pending.take() {
            Some(event) => Ok(event),
            None => rx.recv_timeout(Duration::from_millis(50)),
        };
        match received {
            Ok(Event::Key(key)) if key.code == KeyCode::Esc && !screen.detail_open() => {
                armed = !armed;
                if armed {
                    screen.set_alert(Some("× press ESC again to interrupt"));
                } else {
                    cancel.cancel();
                    screen.set_alert(Some("× Interrupting"));
                }
                screen.repaint();
            }
            Ok(Event::Key(key)) => {
                if armed {
                    armed = false;
                    screen.set_alert(None);
                }
                match screen.apply_key(key) {
                    ui::Action::Submit if !screen.is_empty() && queued.is_none() => {
                        queued = Some(screen.take());
                    }
                    ui::Action::Explore => shown.flip(screen),
                    // A line Ctrl-C settled here is a history step like any
                    // other, and `Screen` already holds it: the caller drains
                    // it with `take_dropped` once the work is over.
                    ui::Action::Dropped => {}
                    ui::Action::Eof => {
                        // Ctrl-D ends input: the work stops and the session
                        // ends with it.
                        *ended = true;
                        cancel.cancel();
                        break;
                    }
                    _ => {}
                }
            }
            Ok(Event::Paste(text)) => screen.insert_text(&text),
            Ok(Event::Mouse(mouse)) => screen.mouse(mouse),
            Ok(Event::Resize) => {
                screen.invalidate();
                coalesce_resizes(rx, &mut pending);
            }
            Ok(Event::Eof) => {
                *ended = true;
                cancel.cancel();
                break;
            }
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if handle.is_finished() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                cancel.cancel();
                break;
            }
        }
        // A setter marked the screen; one paint per event.
        screen.repaint();
    }
    (handle.join().ok(), queued)
}

/// The mode the prompt shows while work runs. Shift+Tab flips it at once — the
/// box and the selection row — and the session takes it when the work reaches
/// a point that can: a turn's next round, or the end of the work.
#[derive(Default)]
pub(crate) struct Shown {
    pub(crate) explore: bool,
    /// The selection row in normal mode, then in explore mode.
    rows: [Vec<(ui::Info, String)>; 2],
}

impl Shown {
    pub(crate) fn new(explore: bool, rows: [Vec<(ui::Info, String)>; 2]) -> Self {
        Shown { explore, rows }
    }

    pub(crate) fn flip(&mut self, screen: &mut ui::Screen) {
        self.explore = !self.explore;
        screen.set_explore(self.explore);
        screen.set_info(self.rows[usize::from(self.explore)].clone());
    }
}

/// After a resize, take the rest of the burst the terminal sends while a
/// window edge is dragged: the transcript is re-wrapped once when the drag
/// stops, not once per step. Any other event ends the wait and is handed back
/// for the next iteration.
fn coalesce_resizes(rx: &Receiver<Event>, pending: &mut Option<Event>) {
    let deadline = Instant::now() + Duration::from_millis(50);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(Event::Resize) => continue,
            Ok(other) => {
                *pending = Some(other);
                break;
            }
            Err(_) => break,
        }
    }
}

/// Collect one line from the prompt. Keys are the only input while idle;
/// `idle` runs on every tick, so work that finishes on another thread — the
/// session's title — lands without waiting for a key.
pub(crate) fn readline(
    screen: &mut ui::Screen,
    rx: &Receiver<Event>,
    idle: &mut dyn FnMut(&mut ui::Screen),
) -> Option<Input> {
    screen.repaint();
    let mut pending: Option<Event> = None;
    loop {
        crate::signals::exit_if_requested();
        if let Some(note) = crate::tools::take_note() {
            return Some(Input::Note(note));
        }
        // Work that finishes off the UI thread lands between keys as well as
        // on the idle tick: a fast typist must not hold the title back.
        idle(screen);
        screen.repaint();
        let event = match pending.take() {
            Some(event) => event,
            None => match rx.recv_timeout(IDLE) {
                Ok(event) => event,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            },
        };
        match event {
            Event::Key(key) => match screen.apply_key(key) {
                ui::Action::Submit if screen.is_empty() => {}
                ui::Action::Submit if screen.menu_open() => {
                    return Some(Input::Query(screen.take_query()));
                }
                ui::Action::Submit => return Some(Input::Line(screen.commit())),
                ui::Action::Explore => return Some(Input::Explore),
                // The selection is the host's, not the session's: a quote
                // lands on the line here, whether a turn is running or not.
                ui::Action::Quote => {
                    crate::clip::quote(screen);
                    screen.repaint();
                }
                ui::Action::MenuStep(delta) => {
                    screen.menu_move(delta);
                    screen.repaint();
                }
                ui::Action::MenuAccept => return Some(Input::Menu(screen.menu_selected())),
                ui::Action::MenuDelete => return Some(Input::Delete),
                ui::Action::MenuCancel => {
                    // The list stays in the transcript: a chooser that closes
                    // must not leave blank rows where it was. The query goes
                    // with it — an abandoned filter is not a typed message.
                    screen.clear_menu(true);
                    let _ = screen.take_query();
                    screen.repaint();
                    return Some(Input::Cancel);
                }
                ui::Action::Eof => return None,
                // A queue belongs to a turn, and none is running here.
                ui::Action::Recall => {}
                ui::Action::Dropped => return Some(Input::Dropped),
                ui::Action::None => {
                    screen.repaint();
                }
            },
            Event::Paste(text) => {
                screen.insert_text(&text);
                screen.repaint();
            }
            Event::Mouse(mouse) => {
                screen.mouse(mouse);
                screen.repaint();
            }
            Event::Resize => {
                screen.invalidate();
                coalesce_resizes(rx, &mut pending);
                screen.repaint();
            }
            Event::Eof => return None,
            // A turn's events cannot arrive while idle; drop them if they do.
            _ => {}
        }
    }
}

/// The items a query keeps: a case-insensitive substring of the key, which is
/// what typing matches, never the row with its context window.
pub(crate) fn narrow(items: &[(String, String)], query: &str) -> Vec<(String, String)> {
    let query = query.to_lowercase();
    items
        .iter()
        .filter(|(key, _)| key.to_lowercase().contains(&query))
        .cloned()
        .collect()
}

/// What a chooser does with a row Delete asks it to remove: `Ok` when it is
/// gone, `Err` with the words the transcript shows otherwise.
pub(crate) type Remove<'a> = &'a dyn Fn(&str) -> Result<(), String>;

/// A chooser's own words: what it is called, what typing does to it, the query
/// it opens with, the key its marker starts on — the session already in use, so
/// the list opens where the session is — and what Delete removes, when the
/// chooser removes anything at all.
pub(crate) struct Chooser<'a> {
    pub title: &'a str,
    /// What typing does: `/model` narrows a list, `/sessions` searches one.
    pub verb: &'a str,
    pub query: &'a str,
    pub on: Option<&'a str>,
    pub remove: Option<Remove<'a>>,
}

/// Walk a chooser until Enter, Esc or the end of input: the arrows move, a
/// typed line narrows the list, Enter takes a row. `find` answers a query with
/// the rows to offer, as (key, row) — the key is what Enter is worth, the row
/// what the screen draws.
pub(crate) fn choose(
    screen: &mut ui::Screen,
    rx: &Receiver<Event>,
    opts: &Chooser<'_>,
    find: impl Fn(&str) -> Vec<(String, String)>,
) -> Option<String> {
    let Chooser {
        title,
        verb,
        query,
        on,
        remove,
    } = *opts;
    let mut query = query.trim().to_string();
    // The row the marker stood on when a Delete took a row away, so a run of
    // deletions walks the list instead of jumping back to its top.
    let mut keep: Option<usize> = None;
    loop {
        let found = find(&query);
        if found.is_empty() {
            if query.is_empty() && remove.is_some() {
                // The last row was deleted: there is nothing left to choose.
                screen.clear_menu(false);
                screen.output(&format!("no {} left\n", title.to_lowercase()));
                return None;
            }
            // The header is prose for a title; the sentence needs it lower.
            screen.output(&format!("no {} match {query:?}\n", title.to_lowercase()));
            query.clear();
            continue;
        }
        let rows: Vec<String> = found.iter().map(|(_, row)| row.clone()).collect();
        let del = if remove.is_some() {
            " · Del removes"
        } else {
            ""
        };
        let header = if query.is_empty() {
            format!("{title} (↑↓ · Enter; type to {verb}{del}; Esc)")
        } else {
            format!("{title} matching {query:?} (↑↓ · Enter; type to refine{del}; Esc)")
        };
        screen.set_menu(&header, rows, false);
        if let Some(at) = on
            .and_then(|key| found.iter().position(|(k, _)| k == key))
            .or(keep)
        {
            screen.menu_select(at);
        }
        match readline(screen, rx, &mut |_| {}) {
            Some(Input::Menu(at)) => {
                screen.clear_menu(false);
                return found.get(at).map(|(key, _)| key.clone());
            }
            Some(Input::Delete) => {
                // The chooser stays open and lists what is left, so a run of
                // deletions takes one key each, the marker staying on the row
                // that took the deleted row's place.
                keep = Some(screen.menu_selected());
                if let Some(remove) = remove {
                    if let Some((key, _)) = found.get(screen.menu_selected()) {
                        match remove(key) {
                            Ok(()) => screen.output(&format!("◦ Deleted {key}\n")),
                            Err(e) => screen.error(&format!("axe: {e}\n")),
                        }
                    }
                }
                continue;
            }
            Some(Input::Cancel) | None => {
                screen.clear_menu(true);
                return None;
            }
            Some(Input::Query(line)) | Some(Input::Line(line)) => query = line.trim().to_string(),
            Some(Input::Explore) => continue,
            // Ctrl-C clears the filter like any line, and a filter is not a
            // typed prompt: nothing is written to the history file. The walk
            // still holds what was typed, the way any settled line does.
            Some(Input::Dropped) => continue,
            Some(Input::Note(note)) => {
                crate::tools::restore_note(note);
                continue;
            }
        }
    }
}

/// One value typed at the prompt under `label`, which the alert row holds:
/// Enter takes what was typed, blank included, and Esc or the end of input
/// gives up. The answer is echoed as `label value`, never remembered.
pub(crate) fn field(
    screen: &mut ui::Screen,
    rx: &Receiver<Event>,
    label: &str,
    initial: &str,
) -> Option<String> {
    screen.take();
    screen.insert_text(initial);
    screen.set_alert(Some(label));
    screen.repaint();
    let answer = loop {
        crate::signals::exit_if_requested();
        let event = match rx.recv_timeout(IDLE) {
            Ok(event) => event,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break None,
        };
        match event {
            Event::Key(key) if key.code == KeyCode::Esc && !screen.detail_open() => break None,
            Event::Key(key) => match screen.apply_key(key) {
                ui::Action::Submit => break Some(screen.take().trim().to_string()),
                ui::Action::Eof => break None,
                _ => {}
            },
            Event::Paste(text) => screen.insert_text(&text),
            Event::Mouse(mouse) => screen.mouse(mouse),
            Event::Resize => screen.invalidate(),
            Event::Eof => break None,
            _ => {}
        }
        screen.repaint();
    };
    screen.set_alert(None);
    if answer.is_none() {
        screen.take();
    }
    if let Some(value) = &answer {
        screen.output(&format!("{label} {value}\n"));
    }
    screen.repaint();
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use crate::turn::Queue;
    use crate::ui;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn a_chooser_query_narrows_by_spec_not_by_row() {
        let items = vec![
            (
                "deepseek/deepseek-chat".to_string(),
                "deepseek/deepseek-chat  (128000 ctx)".to_string(),
            ),
            ("local/qwen3".to_string(), "local/qwen3".to_string()),
            (
                "opencode-go/big".to_string(),
                "opencode-go/big  (200000 ctx)".to_string(),
            ),
        ];
        let keys = |query: &str| -> Vec<String> {
            narrow(&items, query)
                .into_iter()
                .map(|(key, _)| key)
                .collect()
        };
        assert_eq!(
            keys(""),
            vec!["deepseek/deepseek-chat", "local/qwen3", "opencode-go/big"]
        );
        assert_eq!(keys("DEEP"), vec!["deepseek/deepseek-chat"]);
        assert_eq!(keys("local"), vec!["local/qwen3"]);
        assert_eq!(keys("go/"), vec!["opencode-go/big"]);
        // The context window is drawn, not searched.
        assert!(keys("ctx").is_empty());
        assert!(keys("open/code").is_empty());
    }

    /// Delete takes the row the marker stands on, the marker stays where it
    /// was so the next Delete takes the row that replaced it, and the chooser
    /// closes once the last row is gone rather than searching an empty list.
    #[test]
    fn a_delete_walks_the_chooser_and_closes_it_when_the_list_empties() {
        let rows = std::cell::RefCell::new(vec!["a".to_string(), "b".into(), "c".into()]);
        let removed = std::cell::RefCell::new(Vec::new());
        let erase = |id: &str| -> Result<(), String> {
            removed.borrow_mut().push(id.to_string());
            rows.borrow_mut().retain(|row| row != id);
            Ok(())
        };
        let (tx, rx) = mpsc::channel();
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        tx.send(key(KeyCode::Down)).unwrap();
        tx.send(key(KeyCode::Delete)).unwrap();
        tx.send(key(KeyCode::Delete)).unwrap();
        tx.send(key(KeyCode::Delete)).unwrap();
        let mut screen = ui::Screen::test_screen(40, 14);
        let picked = choose(
            &mut screen,
            &rx,
            &Chooser {
                title: "Rows",
                verb: "search",
                query: "",
                on: None,
                remove: Some(&erase),
            },
            |_| {
                rows.borrow()
                    .iter()
                    .map(|row| (row.clone(), row.clone()))
                    .collect()
            },
        );
        assert!(picked.is_none(), "nothing was left to pick");
        assert_eq!(*removed.borrow(), vec!["b", "c", "a"]);
        assert!(rows.borrow().is_empty());
        assert!(!screen.menu_open(), "the chooser closed with its last row");
    }

    #[test]
    fn up_takes_back_only_the_lines_the_turn_has_not_read() {
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let queued = [
            Pending {
                line: "read".into(),
                turn: true,
            },
            Pending {
                line: "/help".into(),
                turn: false,
            },
            Pending {
                line: "waiting".into(),
                turn: true,
            },
        ];
        queue.lock().unwrap().push_back("waiting".into());
        let (kept, read) = take_back(&queue, &queued);
        assert_eq!(kept, vec!["/help", "waiting"]);
        assert_eq!(read, 1, "one line was read and its echo is still owed");
        assert!(queue.lock().unwrap().is_empty(), "the rest is taken back");
    }

    /// A note waiting in the queue is what the idle prompt yields, so the
    /// session starts a turn from it.
    #[test]
    fn a_waiting_note_comes_out_of_readline() {
        let _guard = crate::tools::TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_tx, rx) = mpsc::channel();
        let mut screen = ui::Screen::test_screen(40, 10);
        crate::tools::restore_note("[bg] task 1: running (1s)\n".into());
        let got = readline(&mut screen, &rx, &mut |_| {});
        assert!(matches!(got, Some(Input::Note(note)) if note.contains("running")));
    }

    #[test]
    fn a_recalled_queue_lands_above_what_was_typed() {
        let mut screen = ui::Screen::test_screen(40, 10);
        screen.insert_text("typed");
        recall_lines(&mut screen, &["one".to_string(), "two".to_string()]);
        // The waiting lines came first, so they would have been read first.
        assert_eq!(screen.take(), "one\ntwo\ntyped");
        // Nothing typed: the queue is the whole line, and nothing is inserted
        // for an empty one.
        recall_lines(&mut screen, &["only".to_string()]);
        assert_eq!(screen.take(), "only");
        recall_lines(&mut screen, &[]);
        assert!(screen.is_empty());
    }
}
