//! The turn loop: what one user message sets off, until the model answers
//! without calling a tool. A round is one request; between rounds a typed line
//! joins the history and the tool calls the last reply named run.
//!
//! The sinks are the two ways a turn is shown — the screen's channel, and
//! stdout when there is no terminal — so the loop itself never draws.

use std::cell::RefCell;
use std::collections::VecDeque;

use std::panic::catch_unwind;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use ratatui::text::Line;
use serde_json::{json, Value};

use crate::api;
use crate::http::{self, Cancel};
use crate::markdown;
use crate::mcp;
use crate::prompt;
use crate::render::{call_line, call_rows, detail, failed, mark, plain_text, Paint, Row};
use crate::tools;
use crate::ui;

/// One finished tool call as a sink shows it: the call's rows with the outcome
/// on the first, the failure's own words beneath them, and what a click on
/// each opens in place.
pub struct Echo<'a> {
    pub rows: &'a [Row],
    pub mark: (Paint, &'static str),
    pub error: Option<&'a str>,
    pub opens: &'a crate::render::Opens,
}

/// Where a turn's output goes: straight to stdout when piped, onto the channel
/// when a prompt is on screen.
pub trait Sink {
    /// Streamed model text. `TextSink` owns the spacing: finished lines go out
    /// permanently, the unfinished one is exposed as a tail.
    fn text(&mut self, text: &str);
    /// Streamed reasoning. Shown or not is the sink's business; when it is
    /// hidden, one line with its duration stands in for it.
    fn reasoning(&mut self, text: &str);
    /// A transient label for the live region: a request waiting for the
    /// provider, a running command.
    fn status(&mut self, text: &str);
    /// One tool call, finished: the call's rows with its outcome on the first,
    /// the failure's own words beneath them, and what a click opens.
    fn echo(&mut self, echo: &Echo);
    /// The round that ended is not an answer the model finished: the provider
    /// cut it at its limit, or the stream died before the protocol ended it.
    /// A line of the harness's own, under the text it is about.
    fn cut(&mut self, why: &str);
    /// A line typed during the turn, which the turn has just appended to the
    /// history. Piped output has no queue, and nothing to say.
    fn user(&mut self, _line: &str) {}
    /// The turn took the mode the prompt switched to: its note is in the
    /// history, and the servers restarted under it with these complaints.
    /// Piped output has no prompt to switch.
    fn mode(&mut self, _mode: tools::Mode, _notices: &[String]) {}
    /// A round's text is over; close its last line if it wrote one.
    fn end_round(&mut self);
}

#[derive(Default)]
pub struct PlainSink {
    out: TextSink,
    md: markdown::Stream,
    /// The line being written: the stream ends wherever the provider felt
    /// like it, and a line is only a line once its newline arrives.
    partial: String,
    /// The last block written: the blank line between two blocks is the
    /// writer's, and `ui::separated` decides where it goes, so stdout and the
    /// screen space the transcript the same way.
    last: Option<ui::Block>,
    /// The next block starts at the top, dropping the blank row a reply carries
    /// to separate it from what came before: on a run's first answer there is
    /// nothing above it.
    flush_top: bool,
    /// Whether `/thoughts` is on: the reasoning text is never printed in a
    /// pipe, but its duration then stands in for it on stderr.
    thoughts: bool,
    /// When the round's reasoning began, for the duration line.
    thought: Option<std::time::Instant>,
}

impl PlainSink {
    /// The sink for the first answer of a run, whose block sits flush at the
    /// top of stdout.
    pub fn flush_top() -> Self {
        PlainSink {
            flush_top: true,
            ..PlainSink::default()
        }
    }

    /// Whether `/thoughts` is on, read by the turn that builds the sink.
    pub fn with_thoughts(mut self, on: bool) -> Self {
        self.thoughts = on;
        self
    }

    /// The round's hidden reasoning ends with the first thing that follows it,
    /// or with the round: when the toggle is on, its duration takes its place
    /// on stderr, where the harness's own lines go.
    fn end_thought(&mut self) {
        if let Some(start) = self.thought.take() {
            crate::text::err(&format!(
                "Thought ({:.1}s)\n",
                start.elapsed().as_secs_f32()
            ));
        }
    }

    fn write(&mut self, lines: Vec<Line<'static>>, block: ui::Block) {
        if lines.is_empty() {
            return;
        }
        let mut buf = String::new();
        // The block the session opens with keeps the margin `TextSink` puts
        // there; every later one is separated by the same rule the screen uses.
        if self.last.is_some() && ui::separated(self.last, block) {
            buf.push('\n');
        }
        self.last = Some(block);
        for line in &lines {
            buf.push_str(&markdown::ansi(line));
            buf.push('\n');
        }
        let mut done = String::new();
        self.out.push(&buf, &mut done);
        if std::mem::take(&mut self.flush_top) {
            trim_top(&mut done);
        }
        crate::text::out(&done);
    }

    fn flush(&mut self) {
        let mut lines = Vec::new();
        let rest = std::mem::take(&mut self.partial);
        if !rest.is_empty() {
            self.md.push(&rest, 0, &mut lines);
        }
        self.md.flush(0, &mut lines);
        self.write(lines, ui::Block::Text);
    }
}

/// The one blank row `TextSink` puts before a reply is the row between two
/// blocks. A run's first block has nothing above it, so that row is dropped.
fn trim_top(done: &mut String) {
    if done.starts_with('\n') {
        done.remove(0);
    }
}

impl Sink for PlainSink {
    fn text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.end_thought();
        self.partial.push_str(text);
        let Some(last) = self.partial.rfind('\n') else {
            return;
        };
        let finished: String = self.partial.drain(..=last).collect();
        for line in ui::split(&finished) {
            let mut lines = Vec::new();
            self.md.push(line, 0, &mut lines);
            self.write(lines, ui::Block::Text);
        }
    }

    fn status(&mut self, _text: &str) {}

    fn echo(&mut self, echo: &Echo) {
        self.end_thought();
        self.flush();
        // A tool call is the harness's account of the turn, not the answer: a
        // piped run keeps stdout for the model's text and puts this on stderr,
        // where it is visible when asked for and never inside the answer.
        if self.last.is_some() && ui::separated(self.last, ui::Block::Tool) {
            crate::text::err("\n");
        }
        self.last = Some(ui::Block::Tool);
        // Styled, and stripped, by stderr: a run whose stdout is a file
        // still writes these rows to the user's terminal.
        for row in crate::render::marked(echo.rows.to_vec(), echo.mark) {
            let line: String = row
                .iter()
                .map(|(paint, text)| paint.ansi_err(text))
                .collect();
            crate::text::err(&format!("{line}\n"));
        }
        if let Some(error) = echo.error {
            crate::text::err(&format!("    {}\n", Paint::Red.ansi_err(error)));
        }
    }

    fn cut(&mut self, why: &str) {
        // The account of a round, not the answer: stderr, like a call's line.
        // `end_round` has already put the text the line is about on stdout.
        crate::text::warn(why);
    }

    fn end_round(&mut self) {
        self.end_thought();
        self.flush();
        self.out.commit();
        if self.out.take_wrote() {
            crate::text::out("\n");
        }
    }

    fn reasoning(&mut self, _text: &str) {
        // The text of a thought is never printed in a pipe; its cost is, when
        // the toggle that says the user wants it is on.
        if self.thoughts {
            self.thought.get_or_insert_with(std::time::Instant::now);
        }
    }
}

/// Lines typed during a turn, waiting for the boundary that lets them join it:
/// a queue, drained whole at each boundary, so nothing typed is lost to a round
/// already streaming.
pub type Queue = Arc<Mutex<VecDeque<String>>>;

/// What a turn's queue holds now, oldest first; empty without a queue. A lock
/// a panic poisoned still holds the lines, so they are taken all the same.
fn take_queue(queue: Option<&Queue>) -> Vec<String> {
    let Some(queue) = queue else {
        return Vec::new();
    };
    queue
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .drain(..)
        .collect()
}

/// The last round's token count, and the history's size when it was taken:
/// what was appended after that round is estimated on top of the count.
#[derive(Debug)]
pub struct Measured {
    pub usage: api::Usage,
    pub bytes: u64,
}

/// What a turn ended as: the last round's count, and whether the user's
/// interrupt is what stopped it. A cancel that lands after the model's answer
/// was whole is not an interrupted turn.
#[derive(Debug)]
pub struct Ended {
    pub measured: Option<Measured>,
    pub stopped: bool,
}

/// One turn, from the request that starts it to the answer that ends it. The
/// provider is transport here — endpoint, key, headers — because that is all a
/// turn talks to; the session's model, its extra body fields and its mode are
/// the rest.
pub struct Turn<'a> {
    pub ep: &'a http::Endpoint,
    pub key: Option<&'a str>,
    pub headers: &'a [(String, String)],
    pub model: &'a str,
    /// Request-body fields for the thinking level, when one is set.
    pub extra: Option<&'a Value>,
    pub mode: tools::Mode,
    /// Whether the prompt shows explore mode, read at each round boundary: a
    /// switch pressed while the turn runs reaches the next round, not the
    /// next turn. `None` where nothing can switch it.
    pub explore: Option<&'a AtomicBool>,
    /// A line typed while the turn runs, taken at the next round boundary.
    pub queue: Option<&'a Queue>,
    /// A `[bg]` note opened this turn, not a line the user typed: a reply
    /// with no text is silence, not a round that returned nothing.
    pub quiet: bool,
    pub cancel: &'a Cancel,
}

/// The history a turn appends to. The live session writes each message to its
/// log as it goes; the turn only appends, and never decides what is persisted.
pub trait History {
    fn push(&mut self, message: Value);
    /// State the history announces but the log never keeps: a mode note.
    fn note(&mut self, message: Value);
    /// A record the log keeps and no request carries: a child session's answer
    /// and trace, which the transcript shows collapsed and a click opens.
    fn display(&mut self, _record: Value) {}
    fn messages(&self) -> &[Value];
    /// The history's size in bytes, as the fill counts it.
    fn bytes(&self) -> u64 {
        crate::store::history_bytes(self.messages())
    }
}

/// Rounds until the model answers without calling a tool. Ends early on an
/// interrupt, leaving the user message unanswered, which is what happened.
pub fn run_turn(
    turn: &Turn,
    history: &mut dyn History,
    sink: &mut dyn Sink,
) -> Result<Ended, String> {
    let tools = &*tools::definitions();
    // The last round's own count. It measures the whole request, so it is the
    // fill; `None` when no round reported one.
    let mut used: Option<Measured> = None;
    // The mode in force: the turn's own, until a switch reaches a boundary.
    let mut mode = turn.mode;

    loop {
        // An interrupt ends the turn here too: no further round is started.
        if turn.cancel.cancelled() {
            return Ok(Ended {
                measured: used,
                stopped: true,
            });
        }
        // A switch pressed during the last round takes effect here, where no
        // call is running and the next request does not exist yet: the model
        // reads the note and carries on under the new rules.
        if let Some(explore) = turn.explore {
            let wanted = match explore.load(Ordering::Relaxed) {
                true => tools::Mode::Explore,
                false => tools::Mode::Normal,
            };
            if wanted != mode {
                mode = wanted;
                history.note(prompt::mode_note(mode));
                // A running server cannot be narrowed or widened, so it
                // restarts under the new mode; the row says so meanwhile.
                if mcp::configured() {
                    sink.status("Restarting MCP servers");
                }
                let notices = mcp::restart(mode.explore());
                sink.mode(mode, &notices);
            }
        }
        // A line typed during the turn joins it here, at the only boundary
        // there is: every tool result the last reply named has been answered,
        // and this request does not exist yet, so the model reads it before
        // answering instead of after the turn. A round already streaming cannot
        // see it, and a reply that ends the turn has no round to reach.
        for line in take_queue(turn.queue) {
            history.push(json!({ "role": "user", "content": line }));
            sink.user(&line);
        }
        // The request is in flight and nothing may reach the sink for the whole
        // round: a provider prefills a long history before it streams a byte,
        // and the arguments of a tool call arrive as deltas the sinks never
        // see. The row says what the turn is doing until a more specific state
        // — the answer, a thought, the command being run — replaces it.
        sink.status("Waiting for provider");
        // A speed belongs to the round that measured it: one that reports no
        // count, or is cut, leaves none rather than an earlier round's.
        if let Some(count) = &mut used {
            count.usage.decode = None;
        }

        // Both callbacks borrow the sink, so it is shared rather than captured
        // twice. The borrow ends with the block, so the turn can still report
        // through it after the stream is over.
        let result = {
            let sink = RefCell::new(&mut *sink);
            api::stream_chat(
                turn.ep,
                turn.key,
                turn.headers,
                turn.model,
                history.messages(),
                tools,
                turn.extra,
                turn.cancel,
                |text| sink.borrow_mut().text(text),
                |text| sink.borrow_mut().reasoning(text),
            )
        };
        let reply = match result {
            Ok(reply) => reply,
            // Closing the socket under a read is how the interrupt unblocks
            // it; the error is the interruption, not a failure. What arrived
            // is still printed, but the turn is over.
            Err(_) if turn.cancel.cancelled() => {
                sink.end_round();
                return Ok(Ended {
                    measured: used,
                    stopped: true,
                });
            }
            // The text that streamed before the failure is on screen; its
            // unfinished last line is closed before the error goes under it.
            Err(e) => {
                sink.end_round();
                return Err(e);
            }
        };
        let mut reply = reply;
        fresh_ids(&mut reply.calls, &*history);
        if reply.dropped > 0 {
            // The cap stays — a provider's index sizes nothing here — but the
            // loss is said: the history names only the calls that survived.
            sink.cut(&format!(
                "{} tool call{} dropped: the reply named more than {} or one with no name",
                reply.dropped,
                if reply.dropped == 1 { "" } else { "s" },
                api::CALLS_MAX
            ));
        }
        // The provider's own numbers, kept whole: the fill is a display, not a
        // request. The bytes at the measured round come with them, so what
        // arrives after it is estimated on top rather than dropped.
        if let Some(count) = &reply.usage {
            used = Some(Measured {
                usage: *count,
                bytes: history.bytes(),
            });
        }
        sink.end_round();
        // A shut-down read can also end the stream without an error, and an
        // interrupt can land between the last chunk and this check. A reply
        // whose stream had already ended is a whole answer, so the session
        // keeps what the user can see; one whose stream had not is a cut
        // reply, and a cut reply is not an assistant message.
        if turn.cancel.cancelled() {
            if keep_on_cancel(&reply) {
                history.push(assistant_message(&reply));
            }
            return Ok(Ended {
                measured: used,
                stopped: true,
            });
        }

        // What was missing from the round, when something was: a provider
        // that ended it at its limit, or a stream that died. The text before
        // the cut is the model's, so it stays in the history with the line
        // under it that says it is not whole.
        let cut = reply.cut();
        if reply.calls.is_empty() {
            history.push(assistant_message(&reply));
            if let Some(why) = cut {
                sink.cut(why);
            } else if reply.text.trim().is_empty() && !turn.quiet {
                // Neither text nor a call: the turn would end with nothing
                // above the user's line, so the line says what the reply did.
                // A `[bg]` note is answered with nothing when it needs
                // nothing: there the empty reply is the answer.
                sink.cut(&format!(
                    "the model returned nothing ({})",
                    crate::summary::no_text(&reply)
                ));
            }
            return Ok(Ended {
                measured: used,
                stopped: false,
            });
        }

        let calls: Vec<Value> = reply
            .calls
            .iter()
            .map(|call| {
                json!({
                    "id": call.id,
                    "type": "function",
                    "function": {
                        "name": call.name,
                        "arguments": call.arguments,
                    }
                })
            })
            .collect();
        let mut message = assistant_message(&reply);
        message["tool_calls"] = json!(calls);
        history.push(message);
        // A cut round's arguments can be half of what the model meant, so no
        // call of it runs; each is still answered, as an interrupted one is.
        if let Some(why) = cut {
            for message in unanswered(&reply.calls, 0, "the reply was cut") {
                history.push(message);
            }
            sink.cut(why);
            return Ok(Ended {
                measured: used,
                stopped: false,
            });
        }

        // An interrupt can land before a call runs or between two of them.
        // Every id the assistant message named still owes a result: a strict
        // provider refuses the next request until each `tool_call_id` is
        // answered, and the history is what a resumed session replays.
        let mut answered = 0;
        for call in &reply.calls {
            if turn.cancel.cancelled() {
                break;
            }
            // What is running, while it runs: the finished rows appear below
            // once there is a result to put on them.
            sink.status(&plain_text(&call_line(call, mode.explore())));
            // A tool that panics must still leave a result: the assistant
            // message above already named the call, and a missing result
            // outlives the turn in the log.
            let result =
                catch_unwind(|| tools::execute(&call.name, &call.arguments, turn.cancel, mode))
                    .unwrap_or_else(|_| {
                        format!("error: {} panicked; the call was not run", call.name)
                    });
            // A child session's trace is display-only: the model gets the
            // result, the transcript a summary row that opens the whole of it,
            // and the log a record no request carries.
            let run = tools::take_agent_run().filter(|_| call.name == "agent");
            let error = failed(&call.name, &result).then(|| detail(&result));
            let rows = match &run {
                Some(run) => crate::render::agent_rows(run),
                None => call_rows(call, Some(mode.explore()), Some(&result)),
            };
            let opens = match &run {
                Some(run) => crate::render::agent_opens(run),
                None => crate::render::opens(call, &rows, &result),
            };
            sink.echo(&Echo {
                rows: &rows,
                mark: mark(&call.name, &result),
                error: error.as_deref(),
                opens: &opens,
            });
            history.push(tool_message(&call.id, &result));
            if let Some(run) = &run {
                history.display(run.record(&call.id));
            }
            answered += 1;
        }
        for message in unanswered(&reply.calls, answered, "interrupted by user (ESC)") {
            history.push(message);
        }
        if answered < reply.calls.len() {
            // The loop stopped between calls because of the interrupt.
            return Ok(Ended {
                measured: used,
                stopped: turn.cancel.cancelled(),
            });
        }
    }
}

/// Whether an interrupted round had already produced the whole answer: the
/// stream ended and the reply named no call. Anything else is a reply the
/// interrupt cut, which the history must not keep as if it were finished.
fn keep_on_cancel(reply: &api::Reply) -> bool {
    reply.complete && reply.calls.is_empty()
}

/// A server that streams a call without an `id` gets one from the parser
/// (`call_0`, …), and the next round would mint the same name again. The
/// history pairs each result with its call by id and a strict provider refuses
/// a repeated one, so an id the history already holds is replaced.
fn fresh_ids(calls: &mut [api::ToolCall], history: &dyn History) {
    let mut taken: Vec<String> = history
        .messages()
        .iter()
        .filter_map(|message| message["tool_calls"].as_array())
        .flatten()
        .filter_map(|call| call["id"].as_str().map(str::to_string))
        .collect();
    for call in calls {
        if !taken.contains(&call.id) {
            taken.push(call.id.clone());
            continue;
        }
        let mut n = 0;
        let id = loop {
            let candidate = format!("call_{n}");
            if !taken.contains(&candidate) {
                break candidate;
            }
            n += 1;
        };
        call.id = id;
        taken.push(call.id.clone());
    }
}

/// A tool result as it goes back into the history.
fn tool_message(id: &str, content: &str) -> Value {
    json!({ "role": "tool", "tool_call_id": id, "content": content })
}

/// The calls of a round that never ran, as results, under the reason it did
/// not. The provider wants one per `tool_call_id` before the next request, and
/// a resumed session replays whatever the log holds, so a gap here outlives
/// the turn.
fn unanswered(calls: &[api::ToolCall], answered: usize, why: &str) -> Vec<Value> {
    calls[answered.min(calls.len())..]
        .iter()
        .map(|call| tool_message(&call.id, &format!("error: {why}; the call was not run")))
        .collect()
}

/// The assistant message as it goes back into the history. Thinking-mode
/// providers (DeepSeek with `tools`, and the servers that share the extension)
/// reject the next request unless the reasoning they streamed is returned.
fn assistant_message(reply: &api::Reply) -> Value {
    let mut message = json!({ "role": "assistant", "content": reply.text });
    if !reply.reasoning.is_empty() {
        // Back under the name it arrived with: a provider that streams
        // `reasoning` does not read `reasoning_content`.
        let field = reply.reasoning_field.unwrap_or("reasoning_content");
        message[field] = json!(reply.reasoning);
    }
    message
}

/// Streams model text to stdout, holding back newlines at the edges. Providers
/// pad `content` differently (leading or trailing blank lines); the harness
/// owns spacing, so those would otherwise widen the gap between blocks by an
/// amount that varies per reply.
#[derive(Default)]
pub struct TextSink {
    started: bool,
    /// Blank lines to emit before the next text: a provider pads `content`
    /// differently, and the gap is only real once the next line starts.
    pending: usize,
    wrote: bool,
}

impl TextSink {
    /// Feed streamed text and append whatever may be printed now.
    ///
    /// Text is emitted as it arrives: holding a line until its newline would
    /// mean nothing appears until the line ends.
    pub fn push(&mut self, text: &str, out: &mut String) {
        for ch in text.chars() {
            if ch == '\n' {
                if self.started {
                    self.pending += 1;
                }
                continue;
            }
            if !self.started {
                self.started = true;
                // Piped output has no screen to put the blank row between two
                // blocks, so the reply carries its own. Emitted here, not per
                // round: a round with no text must not widen the gap between
                // two tool calls. `Screen::write` inserts its own separator and
                // reads this one as the empty line it is.
                out.push('\n');
            }
            for _ in 0..self.pending {
                out.push('\n');
            }
            self.pending = 0;
            self.wrote = true;
            out.push(ch);
        }
    }

    /// Whether the reply wrote anything since the last call, clearing it.
    pub fn take_wrote(&mut self) -> bool {
        std::mem::take(&mut self.wrote)
    }

    /// End the reply: blank lines held back at its tail are dropped, since the
    /// harness owns the spacing between blocks.
    pub fn commit(&mut self) {
        self.pending = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The turn every loop test runs: model `m`, normal mode, no key, no
    /// thinking fields; only the server, the interrupt and the queue vary.
    fn turn_at<'a>(
        ep: &'a http::Endpoint,
        cancel: &'a Cancel,
        queue: Option<&'a Queue>,
    ) -> Turn<'a> {
        Turn {
            ep,
            key: None,
            headers: &[],
            model: "m",
            extra: None,
            mode: tools::Mode::Normal,
            explore: None,
            queue,
            quiet: false,
            cancel,
        }
    }

    #[test]
    fn an_interrupted_round_answers_every_call_it_named() {
        let calls = vec![
            api::ToolCall {
                id: "a".into(),
                name: "read".into(),
                arguments: "{}".into(),
            },
            api::ToolCall {
                id: "b".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            },
        ];
        // A round that ran both owes nothing.
        assert!(unanswered(&calls, 2, "interrupted").is_empty());
        // One cut short answers the rest, so the next request is accepted.
        let rest = unanswered(&calls, 1, "interrupted by user (ESC)");
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0]["role"], "tool");
        assert_eq!(rest[0]["tool_call_id"], "b");
        let say = rest[0]["content"].as_str().unwrap();
        assert!(
            say.contains("interrupted") && say.contains("not run"),
            "{say}"
        );
        // A round interrupted before the first call still answers both.
        assert_eq!(unanswered(&calls, 0, "interrupted").len(), 2);
        // The reason is the round's, not the mechanism's.
        let cut = unanswered(&calls, 0, "the reply was cut");
        assert_eq!(cut.len(), 2);
        assert!(cut[1]["content"].as_str().unwrap().contains("was cut"));
    }

    /// A reply as the assembler would hand it over, with only the two facts
    /// `keep_on_cancel` reads to vary.
    fn reply_with(calls: Vec<api::ToolCall>, complete: bool) -> api::Reply {
        api::Reply {
            reasoning_field: None,
            text: "answer".into(),
            reasoning: String::new(),
            calls,
            usage: None,
            finish_reason: Some("stop".into()),
            complete,
            dropped: 0,
        }
    }

    #[test]
    fn a_whole_reply_is_the_one_an_interrupt_keeps() {
        assert!(keep_on_cancel(&reply_with(Vec::new(), true)));
        // A stream that had not ended is a cut reply.
        assert!(!keep_on_cancel(&reply_with(Vec::new(), false)));
        // A reply with calls still owes results: it is not a whole answer.
        let call = api::ToolCall {
            id: "c".into(),
            name: "read".into(),
            arguments: "{}".into(),
        };
        assert!(!keep_on_cancel(&reply_with(vec![call], true)));
    }

    #[test]
    fn text_sink_normalizes_reply_spacing() {
        let mut sink = TextSink::default();
        let mut out = String::new();
        sink.push("\n\nhello", &mut out);
        sink.push(" world\n\n", &mut out);
        sink.commit();
        assert_eq!(out, "\nhello world");
        assert!(sink.wrote);
    }

    /// What the turn showed, in order: enough to assert on a whole turn
    /// without a terminal.
    #[derive(Default)]
    struct Recorder {
        seen: Vec<String>,
    }

    impl Sink for Recorder {
        fn text(&mut self, text: &str) {
            self.seen.push(format!("text:{text}"));
        }
        fn reasoning(&mut self, text: &str) {
            self.seen.push(format!("think:{text}"));
        }
        fn status(&mut self, text: &str) {
            self.seen.push(format!("status:{text}"));
        }
        fn echo(&mut self, echo: &Echo) {
            let line = echo
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|(_, text)| text.as_str())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            self.seen
                .push(format!("echo:{line} {} {:?}", echo.mark.1, echo.error));
        }
        fn cut(&mut self, why: &str) {
            self.seen.push(format!("cut:{why}"));
        }
        fn user(&mut self, line: &str) {
            self.seen.push(format!("user:{line}"));
        }
        fn mode(&mut self, mode: tools::Mode, _notices: &[String]) {
            self.seen.push(format!("mode:{}", mode.explore()));
        }
        fn end_round(&mut self) {
            self.seen.push("round".into());
        }
    }

    struct Log(Vec<Value>);

    impl History for Log {
        fn push(&mut self, message: Value) {
            self.0.push(message);
        }
        fn note(&mut self, message: Value) {
            self.0.push(message);
        }
        fn messages(&self) -> &[Value] {
            &self.0
        }
    }

    /// A sink and a history, for the tests that run a whole turn.
    fn log() -> Log {
        Log(vec![json!({ "role": "user", "content": "hi" })])
    }

    #[test]
    fn a_turn_runs_the_calls_a_round_named_and_asks_again() {
        use crate::http::support::{sse, Server};

        let server = Server::new(vec![
            sse(&[
                r#"{"choices":[{"delta":{"content":"let me look"}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"about","arguments":"{}"}}]}}]}"#,
                r#"{"usage":{"prompt_tokens":10,"completion_tokens":2}}"#,
                "[DONE]",
            ]),
            sse(&[r#"{"choices":[{"delta":{"content":"done"}}]}"#, "[DONE]"]),
        ]);
        let cancel = Cancel::new();
        let turn = turn_at(&server.ep, &cancel, None);
        let mut history = log();
        let mut sink = Recorder::default();
        let used = run_turn(&turn, &mut history, &mut sink).unwrap();

        assert_eq!(
            used.measured.map(|m| m.usage.prompt + m.usage.completion),
            Some(12)
        );
        // The call is answered before the second request, and the answer that
        // ends the turn is the assistant message.
        assert_eq!(history.0[1]["tool_calls"][0]["function"]["name"], "about");
        assert_eq!(history.0[2]["role"], "tool");
        assert_eq!(history.0[2]["tool_call_id"], "c1");
        assert_eq!(history.0[3]["content"], "done");
        let echoed = sink
            .seen
            .iter()
            .find(|e| e.starts_with("echo:"))
            .expect("the call is shown");
        assert!(echoed.contains("about") && echoed.contains('✓'), "{echoed}");
        assert!(
            sink.seen.iter().any(|e| e == "status:Waiting for provider"),
            "{:?}",
            sink.seen
        );
        assert_eq!(sink.seen.iter().filter(|e| *e == "round").count(), 2);
        assert!(sink.seen.iter().all(|e| !e.starts_with("cut:")));
    }

    #[test]
    fn a_usage_count_too_large_to_add_is_capped() {
        use crate::http::support::{sse, Server};

        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"ok"}}]}"#,
            r#"{"usage":{"prompt_tokens":18446744073709551615,"completion_tokens":18446744073709551615}}"#,
            "[DONE]",
        ])]);
        let cancel = Cancel::new();
        let turn = turn_at(&server.ep, &cancel, None);
        let mut history = log();
        let mut sink = Recorder::default();
        // The count is the provider's; adding two of them must not wrap.
        assert_eq!(
            run_turn(&turn, &mut history, &mut sink)
                .unwrap()
                .measured
                .map(|m| m.usage.prompt.saturating_add(m.usage.completion)),
            Some(u64::MAX)
        );
    }

    /// A turn whose only reply is the fixture, with nothing else to answer.
    fn one_round(frames: &[&str]) -> (Recorder, Log) {
        use crate::http::support::{sse, Server};

        let server = Server::new(vec![sse(frames)]);
        let cancel = Cancel::new();
        let turn = turn_at(&server.ep, &cancel, None);
        let mut history = log();
        let mut sink = Recorder::default();
        run_turn(&turn, &mut history, &mut sink).unwrap();
        (sink, history)
    }

    /// A server that streams no call ids still leaves distinct ones across the
    /// rounds: the next request would otherwise carry the same id twice.
    #[test]
    fn a_nameless_call_gets_a_fresh_id_on_the_next_round() {
        use crate::http::support::{sse, Server};

        let nameless = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"read","arguments":"{\"path\":\"nope.txt\"}"}}]}}]}"#;
        let server = Server::new(vec![
            sse(&[nameless, "[DONE]"]),
            sse(&[nameless, "[DONE]"]),
            sse(&[r#"{"choices":[{"delta":{"content":"done"}}]}"#, "[DONE]"]),
        ]);
        let cancel = Cancel::new();
        let turn = turn_at(&server.ep, &cancel, None);
        let mut history = log();
        let mut sink = Recorder::default();
        run_turn(&turn, &mut history, &mut sink).unwrap();
        let ids: Vec<&str> = history
            .0
            .iter()
            .filter_map(|message| message["tool_calls"].as_array())
            .flatten()
            .filter_map(|call| call["id"].as_str())
            .collect();
        assert_eq!(ids.len(), 2, "{:?}", history.0);
        assert_ne!(ids[0], ids[1], "the same id names two different calls");
        let answered: Vec<&str> = history
            .0
            .iter()
            .filter(|message| message["role"] == "tool")
            .filter_map(|message| message["tool_call_id"].as_str())
            .collect();
        assert_eq!(answered, ids);
    }

    /// A round that named a call axe cannot keep says so: the history names
    /// only the calls that survived.
    #[test]
    fn a_dropped_call_is_reported() {
        use crate::http::support::{sse, Server};

        let server = Server::new(vec![
            sse(&[
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"kept","function":{"name":"about","arguments":"{}"}},{"index":1,"function":{"arguments":"{}"}}]}}]}"#,
                "[DONE]",
            ]),
            sse(&[r#"{"choices":[{"delta":{"content":"done"}}]}"#, "[DONE]"]),
        ]);
        let cancel = Cancel::new();
        let turn = turn_at(&server.ep, &cancel, None);
        let mut history = log();
        let mut sink = Recorder::default();
        run_turn(&turn, &mut history, &mut sink).unwrap();
        let line = sink
            .seen
            .iter()
            .find(|line| line.contains("dropped"))
            .expect("the loss is named");
        assert!(line.contains("1 tool call dropped"), "{line}");
    }

    /// A reply with neither text nor a call is named, the way `/compact`
    /// names one: a silent answer must not look like a harness that dropped it.
    #[test]
    fn an_empty_reply_says_what_the_round_did() {
        let (sink, history) = one_round(&[
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]);
        assert_eq!(history.0.len(), 2);
        let line = sink
            .seen
            .iter()
            .find(|line| line.starts_with("cut:"))
            .expect("a line explains the empty reply");
        assert!(
            line.contains("returned nothing") && line.contains("finish reason: stop"),
            "{line}"
        );
    }

    /// A `[bg]` note's turn is the model's to answer: an empty reply is
    /// silence, so nothing is said about it.
    #[test]
    fn a_quiet_turn_answers_an_empty_reply_with_silence() {
        use crate::http::support::{sse, Server};

        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ])]);
        let cancel = Cancel::new();
        let turn = Turn {
            quiet: true,
            ..turn_at(&server.ep, &cancel, None)
        };
        let mut history = log();
        let mut sink = Recorder::default();
        run_turn(&turn, &mut history, &mut sink).unwrap();
        assert_eq!(history.0.len(), 2, "the empty answer is still in history");
        assert!(
            !sink.seen.iter().any(|line| line.starts_with("cut:")),
            "nothing is said about it: {:?}",
            sink.seen
        );
    }

    #[test]
    fn a_reply_the_provider_cut_is_kept_and_says_so() {
        let (sink, history) = one_round(&[
            r#"{"choices":[{"delta":{"content":"half an ans"}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#,
            "[DONE]",
        ]);
        // What the model wrote before the cut is the user's to see, so the
        // history keeps it; the line under it says it is not whole.
        assert_eq!(history.0.len(), 2);
        assert_eq!(history.0[1]["content"], "half an ans");
        assert!(
            sink.seen
                .contains(&"cut:the reply hit the provider's length limit".to_string()),
            "{:?}",
            sink.seen
        );
    }

    #[test]
    fn a_stream_that_dies_without_done_is_a_cut_reply() {
        let (sink, history) = one_round(&[r#"{"choices":[{"delta":{"content":"half"}}]}"#]);
        assert_eq!(history.0[1]["content"], "half");
        assert!(
            sink.seen
                .contains(&"cut:the stream ended before the reply did".to_string()),
            "{:?}",
            sink.seen
        );
    }

    #[test]
    fn a_provider_error_mid_stream_closes_the_line_it_cut() {
        use crate::http::support::{sse, Server};

        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"half a li"}}]}"#,
            r#"{"error":{"message":"overloaded"}}"#,
        ])]);
        let cancel = Cancel::new();
        let turn = turn_at(&server.ep, &cancel, None);
        let mut history = log();
        let mut sink = Recorder::default();
        let error = run_turn(&turn, &mut history, &mut sink).unwrap_err();
        assert!(error.contains("overloaded"), "{error}");
        // The round is ended, so the sink writes out the line it held.
        assert_eq!(sink.seen.last().map(String::as_str), Some("round"));
        assert_eq!(history.0.len(), 1, "no half an answer in the history");
    }

    #[test]
    fn a_cut_call_round_answers_every_call_and_runs_none() {
        let (sink, history) = one_round(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"bash","arguments":"{\"command\":\"ls\"}"}}]}}]}"#,
        ]);
        // No `[DONE]`: the arguments may be half of what the model meant, so
        // the call is answered as not run and never echoed.
        assert_eq!(history.0.len(), 3);
        assert_eq!(history.0[1]["tool_calls"][0]["id"], "c1");
        assert_eq!(history.0[2]["tool_call_id"], "c1");
        assert!(history.0[2]["content"].as_str().unwrap().contains("cut"));
        assert!(
            sink.seen.iter().all(|e| !e.starts_with("echo:")),
            "{:?}",
            sink.seen
        );
        assert!(
            sink.seen
                .contains(&"cut:the stream ended before the reply did".to_string()),
            "{:?}",
            sink.seen
        );
    }

    #[test]
    fn a_panicking_tool_still_answers_its_call() {
        use crate::http::support::{sse, Server};

        let server = Server::new(vec![
            sse(&[
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"p1","function":{"name":"axe_test_panic","arguments":"{}"}}]}}]}"#,
                "[DONE]",
            ]),
            sse(&[r#"{"choices":[{"delta":{"content":"after"}}]}"#, "[DONE]"]),
        ]);
        let cancel = Cancel::new();
        let turn = turn_at(&server.ep, &cancel, None);
        let mut history = log();
        let mut sink = Recorder::default();
        run_turn(&turn, &mut history, &mut sink).unwrap();

        // The id the assistant message named is answered even though the tool
        // died, and the turn goes on to the round that ends it.
        assert_eq!(history.0[2]["tool_call_id"], "p1");
        assert!(history.0[2]["content"]
            .as_str()
            .unwrap()
            .contains("panicked"));
        assert_eq!(history.0[3]["content"], "after");
    }

    #[test]
    fn a_queued_line_joins_the_turn_at_the_next_round() {
        use crate::http::support::{sse, Server};

        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"ok"}}]}"#,
            "[DONE]",
        ])]);
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        queue.lock().unwrap().push_back("and this".into());
        let cancel = Cancel::new();
        let turn = turn_at(&server.ep, &cancel, Some(&queue));
        let mut history = log();
        let mut sink = Recorder::default();
        run_turn(&turn, &mut history, &mut sink).unwrap();

        assert_eq!(history.0[1]["role"], "user");
        assert_eq!(history.0[1]["content"], "and this");
        assert_eq!(history.0[2]["content"], "ok");
        assert!(sink.seen.contains(&"user:and this".to_string()));
        assert!(queue.lock().unwrap().is_empty());
    }

    #[test]
    fn a_switch_the_prompt_shows_is_taken_at_the_next_round() {
        use crate::http::support::{sse, Server};

        let server = Server::new(vec![
            sse(&[
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"w1","function":{"name":"write","arguments":"{\"path\":\"x\",\"content\":\"y\"}"}}]}}]}"#,
                "[DONE]",
            ]),
            sse(&[r#"{"choices":[{"delta":{"content":"ok"}}]}"#, "[DONE]"]),
        ]);
        // The turn started in normal mode; the prompt already shows explore.
        let explore = AtomicBool::new(true);
        let cancel = Cancel::new();
        let turn = Turn {
            explore: Some(&explore),
            ..turn_at(&server.ep, &cancel, None)
        };
        let mut history = log();
        let mut sink = Recorder::default();
        run_turn(&turn, &mut history, &mut sink).unwrap();

        // The note comes before the request the model reads it in, and the
        // call runs under the mode it announces.
        assert_eq!(history.0[1], prompt::mode_note(tools::Mode::Explore));
        assert_eq!(history.0[2]["tool_calls"][0]["id"], "w1");
        assert!(
            history.0[3]["content"]
                .as_str()
                .unwrap()
                .contains("write is not available"),
            "{:?}",
            history.0[3]
        );
        assert_eq!(history.0[4]["content"], "ok");
        // Taken once: the second boundary finds nothing to change.
        let modes: Vec<_> = sink
            .seen
            .iter()
            .filter(|e| e.starts_with("mode:"))
            .collect();
        assert_eq!(modes, ["mode:true"]);
    }

    #[test]
    fn an_interrupt_before_a_round_starts_asks_nothing() {
        let server = crate::http::support::Server::new(Vec::new());
        let cancel = Cancel::new();
        cancel.cancel();
        let turn = turn_at(&server.ep, &cancel, None);
        let mut history = log();
        let mut sink = Recorder::default();
        assert!(run_turn(&turn, &mut history, &mut sink)
            .unwrap()
            .measured
            .is_none());
        assert_eq!(history.0.len(), 1);
        assert!(sink.seen.is_empty());
    }

    /// A thread that panicked holding the queue poisons it; the lines in it
    /// are still the user's, and the turn still takes them.
    #[test]
    fn a_poisoned_queue_still_gives_its_lines() {
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let held = queue.clone();
        let _ = std::thread::spawn(move || {
            let mut lines = held.lock().unwrap();
            lines.push_back("kept".into());
            panic!("poison the queue");
        })
        .join();
        assert!(queue.lock().is_err(), "the lock is poisoned");
        assert_eq!(take_queue(Some(&queue)), vec!["kept"]);
    }

    #[test]
    fn a_queue_is_drained_once_and_missing_queues_are_empty() {
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        queue.lock().unwrap().push_back("a".into());
        queue.lock().unwrap().push_back("b".into());
        assert_eq!(take_queue(Some(&queue)), vec!["a", "b"]);
        assert!(take_queue(Some(&queue)).is_empty());
        assert!(take_queue(None).is_empty());
    }

    #[test]
    fn an_assistant_message_returns_the_reasoning_it_streamed() {
        let reply = api::Reply {
            text: "answer".into(),
            reasoning: "thought".into(),
            reasoning_field: Some("reasoning_content"),
            calls: Vec::new(),
            usage: None,
            finish_reason: Some("stop".into()),
            complete: true,
            dropped: 0,
        };
        let message = assistant_message(&reply);
        assert_eq!(message["content"], "answer");
        assert_eq!(message["reasoning_content"], "thought");
        // A provider that streamed `reasoning` gets it back under that name.
        let other = api::Reply {
            text: "answer".into(),
            reasoning: "thought".into(),
            reasoning_field: Some("reasoning"),
            calls: Vec::new(),
            usage: None,
            finish_reason: Some("stop".into()),
            complete: true,
            dropped: 0,
        };
        let message = assistant_message(&other);
        assert_eq!(message["reasoning"], "thought");
        assert!(message.get("reasoning_content").is_none());

        let plain = api::Reply {
            reasoning: String::new(),
            ..reply
        };
        assert!(assistant_message(&plain).get("reasoning_content").is_none());
    }

    #[test]
    fn a_text_sink_takes_its_blank_rows_once() {
        let mut sink = TextSink::default();
        let mut out = String::new();
        // No newline: nothing is written yet, and nothing is claimed.
        sink.push("", &mut out);
        assert!(!sink.take_wrote());
        sink.push("first", &mut out);
        assert!(sink.take_wrote());
        assert!(!sink.take_wrote());
        sink.push("\n\n\nsecond", &mut out);
        sink.commit();
        assert_eq!(out, "\nfirst\n\n\nsecond");
    }

    #[test]
    fn a_plain_sink_spaces_blocks_the_way_the_screen_does() {
        let mut sink = PlainSink::default();
        // Text that ends a block, then a tool line, then text again: the blank
        // rows between them come from `ui::separated`, not from the provider.
        sink.text("hello\n\n\n");
        sink.end_round();
        assert!(matches!(sink.last, Some(ui::Block::Text)));
        let rows = [vec![(Paint::Cyan, "read x".to_string())]];
        sink.echo(&Echo {
            rows: &rows,
            mark: (Paint::Green, "ok"),
            error: Some("boom"),
            opens: &crate::render::opens(
                &api::ToolCall {
                    id: String::new(),
                    name: "read".into(),
                    arguments: "{}".into(),
                },
                &rows,
                "boom",
            ),
        });
        assert!(matches!(sink.last, Some(ui::Block::Tool)));
        sink.text("after");
        sink.reasoning("hidden");
        sink.status("ignored");
        sink.end_round();
        assert!(matches!(sink.last, Some(ui::Block::Text)));
    }

    #[test]
    fn a_runs_first_block_drops_one_leading_blank_row() {
        let mut done = "\nhi".to_string();
        trim_top(&mut done);
        assert_eq!(done, "hi");
        // One row is the writer's; a second is the model's own and stays.
        let mut done = "\n\nhi".to_string();
        trim_top(&mut done);
        assert_eq!(done, "\nhi");
        // Nothing above and nothing to drop.
        let mut done = "hi".to_string();
        trim_top(&mut done);
        assert_eq!(done, "hi");
    }
}
