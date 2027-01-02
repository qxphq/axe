//! What a session is: its lifecycle (startup chooser, `/sessions`, `/new`,
//! naming and compaction), model and thinking selection, the slash commands,
//! the agent turn's driver, and the two sinks — the screen's channel and
//! stdout. The keys and the frame are `repl.rs`'s, the prefix `prompt.rs`'s, the
//! transcript's look `render.rs`'s.

mod api;
mod catalog;
mod clip;
mod complete;
mod config;
mod editor;
mod http;
mod markdown;
mod mcp;
mod prompt;
mod render;
mod repl;
mod sandbox;
mod sessions;
mod signals;
mod skills;
mod slash;
mod startup;
mod state;
mod store;
mod summary;
mod text;
mod tools;
mod turn;
mod ui;
mod upgrade;
mod web;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent};
use serde_json::{json, Value};

use prompt::mode_note;
use render::{
    body, call_rows, command_opens, detail, failed, line_of, mark, marked, opens, plain_rows,
    shell_echo, shell_rows, shell_status, Row,
};
use repl::{
    choose, narrow, pump, readline, recall_lines, show_queue, spawn_keys, take_back, Chooser,
    Event, Input, Pending, Shown,
};
use sessions::COMPACT_NOTE;
use startup::{
    dir_label, find, fullness, level, level_names, level_of, models, percent, place, scaled,
    session_id, set_thinking, settle_level, thinking_body, NO_SESSIONS,
};
use store::{weight, Live, Messages, Store};
use text::{strip_control, terminal_text};
use turn::{PlainSink, Queue, Sink, TextSink};

// ---- providers and the command line ----

#[derive(Clone)]
struct Provider {
    name: String,
    cfg: config::ProviderConfig,
    ep: http::Endpoint,
    key: Option<String>,
    headers: Vec<(String, String)>,
    /// Body fields every request carries: the cache-routing session id, and
    /// whether the provider may retain it.
    fields: Value,
    models: Vec<api::ModelInfo>,
}

/// What the arguments ask for. A flag that answers a question is decided before
/// the config, the network or the terminal: none of the three can contribute to
/// it, and all three can fail.
#[derive(Debug, PartialEq)]
enum Cli {
    /// A session.
    Run(Options),
    Version,
    Help,
    /// `axe upgrade`: the install that owns this binary brings it up to date.
    Upgrade,
    /// An argument axe does not take. Ignored, it would look like a setting
    /// that did nothing; named, it is the usage line.
    Unknown(String),
    /// A flag axe takes with a value it cannot take: the flag and the value.
    BadValue(String, String),
}

/// The flags a run takes. `--unsafe` and `--explore` are the two ways a
/// session starts on a mode the config does not choose; `-C`, `-m`,
/// `--thinking` and `--subagents` are what an `agent` call hands a child.
#[derive(Debug, PartialEq, Default)]
struct Options {
    /// `--unsafe` (`-u`): normal mode whatever the config says.
    unsafe_mode: bool,
    /// `--explore`: explore mode whatever the config says.
    explore: bool,
    /// `-C DIR`: the working directory the session runs in.
    dir: Option<String>,
    /// `-m provider/id`: the model the session starts on, over the state and
    /// the config's seed.
    model: Option<String>,
    /// `--thinking LEVEL`: the thinking level the session starts on, over the
    /// state and the config's. What an `agent` call hands its child.
    thinking: Option<String>,
    /// `--no-session`: keep no session file and nothing in the state tree.
    no_session: bool,
    /// `--subagents true|false`: whether this session may call `agent`.
    /// Command-line sessions default to true; an `agent` child gets false.
    /// `None` until the flag is supplied, so even an explicit true is not
    /// mistaken for no flag when `upgrade` checks that no session flag came first.
    subagents: Option<bool>,
    /// `--prompt TEXT`: one request, answered on stdout, and the process ends.
    /// The REPL never starts, so the text is a message, not a line to parse.
    prompt: Option<String>,
}

fn cli(mut args: impl Iterator<Item = String>) -> Cli {
    let mut options = Options::default();
    loop {
        let Some(arg) = args.next() else {
            return Cli::Run(options);
        };
        match arg.as_str() {
            "--version" | "-V" => return Cli::Version,
            "--help" | "-h" => return Cli::Help,
            "upgrade" => {
                if options != Options::default() {
                    return Cli::Unknown(arg);
                }
                return match args.next() {
                    Some(extra) => Cli::Unknown(extra),
                    None => Cli::Upgrade,
                };
            }
            "--unsafe" | "-u" => options.unsafe_mode = true,
            "--explore" => options.explore = true,
            "--no-session" => options.no_session = true,
            "-C" | "-m" | "--prompt" | "--thinking" | "--subagents" => match args.next() {
                Some(value) if arg == "-C" => options.dir = Some(value),
                Some(value) if arg == "--prompt" => options.prompt = Some(value),
                Some(value) if arg == "--thinking" => options.thinking = Some(value),
                Some(value) if arg == "--subagents" => match value.as_str() {
                    "true" => options.subagents = Some(true),
                    "false" => options.subagents = Some(false),
                    _ => return Cli::BadValue(arg, value),
                },
                Some(value) => options.model = Some(value),
                None => return Cli::Unknown(arg),
            },
            _ => return Cli::Unknown(arg),
        }
    }
}

impl Cli {
    /// The mode the session starts in, when the flags name one: `--unsafe` is
    /// explore mode off, `--explore` is it on, and the config's
    /// `explore_by_default` is what a run naming neither follows.
    fn start(&self) -> Option<tools::Mode> {
        match self {
            Cli::Run(options) if options.unsafe_mode => Some(tools::Mode::Normal),
            Cli::Run(options) if options.explore => Some(tools::Mode::Explore),
            _ => None,
        }
    }
}

/// `--help`: what the binary does with and without a terminal, and where the
/// config lives. The manual is `INTERNAL.md`, which `about` hands the model.
fn usage() -> String {
    format!(
        "usage: axe [-u | --unsafe] [-C DIR] [-m MODEL] [--thinking LEVEL] [--subagents BOOL] [--prompt TEXT] [--no-session] [--version | --help | upgrade]

  axe            interactive session in the working directory
  axe < prompts  one request per line; stdout is the model's text
  -u, --unsafe   start with write, edit and a full bash (explore mode off)
  --explore      start in explore mode whatever the config says
  -C DIR         run the session in DIR
  -m MODEL       start on MODEL (`provider/id`), over the state and the config
  --thinking     start on a thinking level, over the state and the config
  --no-session   keep no session file and nothing under the state tree
  --subagents BOOL  allow the agent tool (true, the default, or false)
  --prompt TEXT  one request on a pipe: stdout is its answer, then axe exits
  --version      print the version and exit
  --help         print this and exit
  upgrade        rebuild and replace this install from source (the nix profile
                 element, or install.sh, whichever owns the binary)

config: {}
commands: /help inside a session; the model reads the manual with `about`
",
        config::path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(no config directory)".to_string())
    )
}

fn main() {
    let asked = cli(std::env::args().skip(1));
    match asked {
        // Answered before anything else: no config, no network, no terminal.
        Cli::Version => {
            crate::text::out(&format!("axe {}\n", env!("CARGO_PKG_VERSION")));
            return;
        }
        Cli::Help => {
            crate::text::out(&usage());
            return;
        }
        Cli::Upgrade => {
            match upgrade::run() {
                Ok(line) => crate::text::out(&format!("{line}\n")),
                Err(e) => {
                    crate::text::warn(&format!("upgrade: {e}"));
                    std::process::exit(1);
                }
            }
            return;
        }
        Cli::Unknown(arg) => {
            crate::text::warn(&format!("unknown argument: {}", strip_control(&arg)));
            crate::text::err(&format!("\n{}", usage()));
            std::process::exit(2);
        }
        Cli::BadValue(flag, value) => {
            crate::text::warn(&format!(
                "{}: cannot take {} (expected true or false)",
                strip_control(&flag),
                strip_control(&value)
            ));
            crate::text::err(&format!("\n{}", usage()));
            std::process::exit(2);
        }
        Cli::Run(_) => {}
    }
    // The directory the session runs in: the real cwd, set before anything
    // reads it, so the prompt, the relative paths, the state directory and the
    // project's instructions all agree on it.
    let Cli::Run(options) = &asked else {
        // Version and Help answered, the unknown argument refused: a session
        // is all that is left.
        unreachable!("the arms above returned")
    };
    if let Some(dir) = &options.dir {
        if let Err(e) = std::env::set_current_dir(dir) {
            crate::text::warn(&format!("-C {}: {e}", strip_control(dir)));
            std::process::exit(2);
        }
    }
    if options.unsafe_mode && options.explore {
        crate::text::warn("--unsafe and --explore name opposite modes; name one");
        std::process::exit(2);
    }
    if options.no_session && ui::is_interactive() && options.prompt.is_none() {
        crate::text::warn("--no-session needs a piped session (axe < prompts)");
        std::process::exit(2);
    }
    if options
        .prompt
        .as_deref()
        .is_some_and(|p| p.trim().is_empty())
    {
        crate::text::warn("--prompt needs text: an empty prompt asks nothing");
        std::process::exit(2);
    }
    // A signal ends the process without unwinding, so the cleanup below is
    // the signal thread's too: the terminal goes back first, or the shell
    // that follows a raw one is unusable.
    signals::install();
    let start = asked.start();
    tools::set_subagents(options.subagents.unwrap_or(true));
    let result = startup::run(start, options);
    reap();
    if let Err(e) = result {
        crate::text::warn(&e);
        std::process::exit(1);
    }
}

/// The exit chain, whichever way the process ends: MCP servers are ours and
/// nothing outlives the session that started it, so they go first — a server
/// still alive has the scratch in its write rules and could put a file back
/// under it. A background task's group goes next, because its output lives in
/// the scratch the last line removes; the scratch is the one thing a session
/// creates outside the terminal, and a static's `Drop` never runs. It runs
/// once: a signal that arrives while the session is already ending must not
/// signal a group id the system has recycled.
pub(crate) fn reap() {
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    mcp::shutdown();
    tools::cleanup();
    sandbox::cleanup();
}

/// One tool-less completion for `/compact`. The summary is text, not a turn.
///
/// No `max_tokens`: a cap small enough for a summary of 800 words is small
/// enough for a thinking model to spend on reasoning before it writes a word,
/// and then the answer that arrives is empty. The prompt sets the length;
/// `finish_reason` is what tells a cut-off reply from a silent one.
fn compact_request(
    provider: &Provider,
    model: &str,
    shape: Option<&catalog::Shape>,
    level: Option<&str>,
    messages: &[Value],
    cancel: &http::Cancel,
) -> Result<api::Reply, String> {
    let extra = tool_less_extra(provider, shape, level, 0.0);
    api::stream_chat(
        &provider.ep,
        provider.key.as_deref(),
        &provider.headers,
        model,
        messages,
        &json!([]),
        Some(&extra),
        cancel,
        |_| {},
        |_| {},
    )
}

/// The body of a request that has no tools and no turn: the session's thinking
/// level, so the provider does not think on terms of its own, and the
/// temperature the caller wants.
fn tool_less_extra(
    provider: &Provider,
    shape: Option<&catalog::Shape>,
    level: Option<&str>,
    temperature: f64,
) -> Value {
    let mut extra = request_body(provider, shape, level, false);
    if let Some(body) = extra.as_object_mut() {
        body.insert("temperature".into(), json!(temperature));
    }
    extra
}

/// What a request's body carries beyond the messages and the tools: the
/// provider's own fields, then the answer's ceiling (a turn only: a summary is
/// deliberately uncapped), then the thinking level, the more specific
/// instruction, which wins.
fn request_body(
    provider: &Provider,
    shape: Option<&catalog::Shape>,
    level: Option<&str>,
    ceiling: bool,
) -> Value {
    let mut body = provider.fields.clone();
    let Some(fields) = body.as_object_mut() else {
        return body;
    };
    if ceiling {
        if let Some(tokens) = provider.cfg.max_tokens.filter(|tokens| *tokens > 0) {
            let field = provider
                .cfg
                .max_tokens_field
                .as_deref()
                .unwrap_or("max_tokens");
            fields.insert(field.to_string(), json!(tokens));
        }
    }
    if let Some(Value::Object(extra)) = thinking_body(&provider.cfg, shape, level) {
        for (key, value) in extra {
            fields.insert(key, value);
        }
    }
    body
}

/// A title request in flight, and the way to stop it: a session switch ends
/// the session it names, and the answer would be the wrong session's.
struct Naming {
    rx: Receiver<Option<(String, String)>>,
    cancel: Arc<http::Cancel>,
}

/// The conversation as one plain-text transcript for the summarizing request.
/// API messages would carry `tool_calls` without the `tools` array that defines
/// them, which a strict provider refuses; text cannot. The oldest messages go
/// first when the transcript does not fit `budget`, and the newest always stays.
/// One small completion, without tools. The session header stays: providers
/// that require it would refuse the request otherwise. Like `/compact` it sends
/// no `max_tokens`, so a thinking model cannot spend the answer's budget.
fn title_request(
    provider: &Provider,
    model: &str,
    shape: Option<&catalog::Shape>,
    level: Option<&str>,
    user: &str,
    assistant: &str,
    cancel: &http::Cancel,
) -> Option<String> {
    let messages = summary::naming_messages(user, assistant);
    let extra = tool_less_extra(provider, shape, level, 0.3);
    api::stream_chat(
        &provider.ep,
        provider.key.as_deref(),
        &provider.headers,
        model,
        &messages,
        &json!([]),
        Some(&extra),
        cancel,
        |_| {},
        |_| {},
    )
    .ok()
    .filter(|reply| reply.cut().is_none())
    .map(|reply| reply.text)
}

/// Everything the REPL mutates between turns: the model selection and history.
struct Session {
    /// `--prompt`: the one request this process exists for, when it does. The
    /// text is a message, never a line the REPL parses, so nothing in it can
    /// be taken for a command.
    one: Option<String>,
    /// What this directory remembers. Kept rather than re-read so a `/model`,
    /// `/thinking` or `/thoughts` change is a write, not a reload.
    state: state::State,
    /// `--no-session`: nothing is written under the state tree, so a
    /// selection or a prompt line is kept in memory only.
    no_session: bool,
    /// Ctrl-D or the end of input met work running: the session ends after it.
    ended: bool,
    /// The history size and model an automatic compaction last failed at: it
    /// is not retried every turn (the history has not changed, so the same
    /// request would be paid again). `/compact` always tries.
    compact_failed: Option<(u64, String)>,
    providers: Vec<Provider>,
    provider: usize,
    model: String,
    thinking: Option<String>,
    /// The catalog's levels for the current model, when the provider's config
    /// carries no `thinking` table of its own. `conflicts` is non-empty when
    /// the catalog cannot agree on a model id and the user has not picked yet.
    shape: Option<catalog::Shape>,
    conflicts: Vec<catalog::Shape>,
    /// Explore mode: `read`, the web tools and a confined `bash` only
    /// (`/explore`). Starts from `cfg.explore_by_default`; the history carries
    /// the note.
    mode: tools::Mode,
    /// The last round's token count, from the provider. `None` until a turn
    /// reports one: the fill is then estimated from the history.
    used: Option<u64>,
    /// How much of that prompt the provider served from its cache — and how
    /// much it wrote to it: a cached prefix is the difference between a cheap
    /// session and an expensive one, and the row says so.
    cached: u64,
    cache_write: u64,
    /// The history's size when `used` was measured: what was appended after
    /// the last request is estimated on top, so the fill does not go stale
    /// between rounds.
    used_bytes: u64,
    /// Tokens per second the last turn's final round was written at, when the
    /// provider counted its tokens.
    speed: Option<f64>,
    /// What a request sends: the prompt, the starting notes, the conversation.
    messages: Messages,
    /// The session id: also the provider's `session_header` value.
    sid: String,
    /// The append-only body and its sidecar, when there is a working directory
    /// to keep them in.
    store: Option<Store>,
    /// The directory's recent sessions, newest first, for the startup chooser.
    startup: Vec<sessions::Meta>,
    /// The ids a piped `/sessions` listing numbered, for `/sessions N`.
    picks: Vec<String>,
    /// A background title request, when one is in flight.
    naming: Option<Naming>,
    /// A user-facing warning to render at the next safe point.
    warning: Option<String>,
    /// The skills discovered at startup; the catalogue is in the prompt.
    skills: Vec<skills::Skill>,
    /// The config's `thinking`: `provider/id` -> level, the level a model
    /// switch falls back to when neither this directory nor the default names
    /// one.
    cfg_thinking: Vec<(String, String)>,
    /// The terminal notification a long turn ends with (`"notify"`).
    notify: Option<config::Notify>,
    /// This start wrote the config: the first screen is the model chooser.
    setup: bool,
    /// The providers the start did not wait for, joining as they answer.
    joining: Option<startup::Joining>,
}

fn session_title(meta: &sessions::Meta) -> String {
    if !meta.title.is_empty() {
        meta.title.clone()
    } else if !meta.summary.is_empty() {
        sessions::collapse(&meta.summary, 60)
    } else {
        "(untitled)".to_string()
    }
}

/// One listing row: date, title, size, and whether the body is still packed.
fn session_row(meta: &sessions::Meta) -> String {
    let mut row = format!(
        "{}  {}  ·  {} msgs",
        sessions::stamp(meta.updated),
        session_title(meta),
        meta.messages
    );
    if meta.archived {
        row.push_str("  ·  zip");
    }
    row
}

/// This directory's sessions that match `query`, as (id, row). An empty query
/// keeps them all, newest first.
fn session_rows(
    dir: &std::path::Path,
    metas: &[sessions::Meta],
    query: &str,
) -> Vec<(String, String)> {
    hit_rows(metas, sessions::search(dir, metas, query))
}

/// Search hits as (id, row), the one shape both the chooser and the piped
/// list read.
fn hit_rows(metas: &[sessions::Meta], hits: Vec<sessions::Hit>) -> Vec<(String, String)> {
    hits.into_iter()
        .map(|hit| {
            let meta = &metas[hit.index];
            let mut row = session_row(meta);
            if !hit.snippet.is_empty() {
                row.push_str("  ·  ");
                row.push_str(&hit.snippet);
            }
            (meta.id.clone(), row)
        })
        .collect()
}

// ---- commands ----

/// What a submitted line asks for.
enum Cmd {
    Exit,
    /// Handled already, or nothing to do.
    Continue,
    /// Send this to the model.
    Turn(String),
    /// Replace the history with a summary of it, then carry on.
    Compact,
    /// Run this locally (`!cmd`); the output joins the history without a turn.
    Shell(String),
}

/// A parsed prompt line. Both dispatchers share this so `/model`, `/thinking`
/// and `/sessions` cannot drift in spelling or ordering.
#[derive(Debug, PartialEq)]
enum Command {
    Empty,
    Exit,
    Help,
    New,
    /// None lists or opens the picker; Some is a `provider/id` or bare model id.
    /// The scope says whose selection it becomes: this directory's, or the
    /// default every directory without one starts on.
    Model(Option<String>, Scope),
    /// None prints the current level and the available levels; Some sets one.
    /// The scope says whose default it becomes.
    Thinking(Option<String>, Scope),
    Thoughts,
    /// `/explore [on|off]`: `None` toggles, `Some` sets the side asked for.
    Explore(Option<bool>),
    /// `/mcp [load|add|remove|forget|name]`: the servers and their tools.
    Mcp(String),
    /// `/provider`: add, edit or remove a provider in the config.
    Provider,
    /// A chooser in the interactive run, a numbered list when piped.
    Sessions(Option<String>),
    /// Replace the history with a summary of itself; `Some` sets the token
    /// count the session compacts at instead (0 clears it).
    Compact(Option<u64>),
    Skills,
    /// `/skill:name request`: the body becomes the user turn.
    Skill(String, String),
    Shell(String),
    Turn(String),
    Unknown(String),
}

/// Whose selection a `/model` or `/thinking` line becomes.
#[derive(Debug, PartialEq, Clone, Copy)]
enum Scope {
    /// This directory's state file.
    Dir,
    /// The state root's `default.json`, which a directory with no pin follows.
    Global,
}

/// Split such a line's argument into a scope and the rest. `-g`/`--global` is a
/// flag only as a whole word, so a model id that starts with it stays a model.
fn scope_arg(rest: &str) -> (Scope, Option<String>) {
    let rest = rest.trim();
    for flag in ["--global", "-g"] {
        if let Some(after) = rest.strip_prefix(flag) {
            if after.is_empty() || after.starts_with(char::is_whitespace) {
                let spec = after.trim();
                return (
                    Scope::Global,
                    if spec.is_empty() {
                        None
                    } else {
                        Some(spec.to_string())
                    },
                );
            }
        }
    }
    (
        Scope::Dir,
        if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        },
    )
}

fn parse_command(line: &str) -> Command {
    let input = line.trim();
    if input.is_empty() {
        return Command::Empty;
    }
    match input {
        "/exit" | "/quit" => return Command::Exit,
        "/help" => return Command::Help,
        "/new" => return Command::New,
        "/compact" => return Command::Compact(None),
        "/model" => return Command::Model(None, Scope::Dir),
        "/thinking" => return Command::Thinking(None, Scope::Dir),
        "/thoughts" => return Command::Thoughts,
        "/explore" => return Command::Explore(None),
        "/mcp" => return Command::Mcp(String::new()),
        "/provider" => return Command::Provider,
        "/sessions" => return Command::Sessions(None),
        "/skills" => return Command::Skills,
        _ => {}
    }
    if let Some(rest) = input.strip_prefix("/compact ") {
        let rest = rest.trim();
        if let Some(value) = rest.strip_prefix("--at ") {
            if let Ok(at) = value.trim().parse::<u64>() {
                return Command::Compact(Some(at));
            }
        }
        return Command::Unknown(input.to_string());
    }
    if let Some(rest) = input.strip_prefix("/model ") {
        let (scope, spec) = scope_arg(rest);
        return Command::Model(spec, scope);
    }
    if let Some(rest) = input.strip_prefix("/explore ") {
        return match rest.trim() {
            "on" => Command::Explore(Some(true)),
            "off" => Command::Explore(Some(false)),
            _ => Command::Unknown(input.to_string()),
        };
    }
    if let Some(rest) = input.strip_prefix("/mcp ") {
        return Command::Mcp(rest.trim().to_string());
    }
    if let Some(rest) = input.strip_prefix("/thinking ") {
        let (scope, level) = scope_arg(rest);
        return Command::Thinking(level, scope);
    }
    if let Some(rest) = input.strip_prefix("/sessions ") {
        return Command::Sessions(Some(rest.trim().to_string()));
    }
    if let Some(rest) = input.strip_prefix("/skill:") {
        let rest = rest.trim();
        if rest.is_empty() {
            return Command::Unknown(input.to_string());
        }
        let (name, request) = match rest.split_once(char::is_whitespace) {
            Some((name, request)) => (name, request.trim()),
            None => (rest, ""),
        };
        return Command::Skill(name.to_string(), request.to_string());
    }
    if let Some(rest) = input.strip_prefix('!') {
        let command = rest.trim();
        return if command.is_empty() {
            Command::Empty
        } else {
            Command::Shell(command.to_string())
        };
    }
    if input.starts_with('/') {
        return Command::Unknown(input.to_string());
    }
    // The message is what was typed, not what the command table matched: a
    // leading indent is markdown the model should see, and the transcript
    // echoes the same bytes.
    Command::Turn(line.to_string())
}

/// A skill name that can be typed as one word after `/skill:`.
fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

const HELP: &str = "/model [id]        list the models, or switch to one for this directory\n\
                    /model -g [id]     set the model new directories start with\n\
                    /thinking [level]  show the current and available levels, or set one\n\
                    /thinking -g [level]  show or set the level new directories start with\n\
                    /thoughts          show or hide the model's reasoning\n\
                    /sessions [query]  list, search and resume sessions; Del deletes\n\
                    /compact           replace the history with a summary of itself\n\
                    /compact --at N    compact on its own at N tokens (0 clears it)\n\
                    /skills            list the skills and where they came from\n\
                    /mcp [name]        list MCP servers or show one\n\
                    /mcp load <name>   start a server marked autoload: false\n\
                    /mcp add <name> ...  add a server (--project, --url, --env, --header)\n\
                    /mcp remove <name>  drop a server from the MCP config\n\
                    /mcp forget        forget the project file's approval\n\
                    /mcp list          every server and whether it is running\n\
                    /mcp help          the verbs and their flags\n\
                    /provider          add, edit or remove a provider in the config\n\
                    /skill:name [request]  run a skill on a request\n\
                    /new               start a new session\n\
                    /explore [on|off]  switch explore mode (or set it): the model reads, cannot change files\n\
                    !cmd               run a shell command; its output joins the context\n\
                    /help              the commands, the keys and where the config lives\n\
                    /exit, /quit       quit\n\
                    \n\
                    Tab                complete a command or a path\n\
                    ↑ ↓                walk the candidates, then this directory's history\n\
                    ↑ while a turn runs  pull your queued lines back into the prompt\n\
                    Ctrl+R             search that history\n\
                    Alt+Q              quote the selection into the prompt\n\
                    Shift+Tab          switch explore mode\n\
                    PageUp, PageDown   scroll the transcript a page\n\
                    Alt+↑ ↓            scroll the transcript a row\n\
                    Ctrl+End           jump the transcript to the newest row\n\
                    Esc                close a list or a row opened in place; \n\
                                       press twice to stop the model\n\
                    Ctrl+J, Alt+Enter  new line\n\
                    Ctrl+D             end input\n";

/// `/help`: the command list, then where the two input files are read from.
/// The paths are resolved rather than written out, because `XDG_CONFIG_HOME`
/// moves them; the keys are the manual's to describe, not a list here.
fn help_text() -> String {
    format!(
        "{HELP}\nconfig: {}\n  \
         every key is described in the manual; the model reads it with `about`\n\
         MCP servers: {} for every directory, <repo>/.mcp.json for one project",
        config::path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(no config directory)".to_string()),
        mcp::global_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(no config directory)".to_string()),
    )
}

// ---- the session ----

/// What the sandbox said about itself at startup, when it is weaker than the
/// mode note promises. The terminal hears it once; the history carries it too,
/// so the model is never told a confinement the kernel is not enforcing.
static SANDBOX_NOTE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Keep the startup line for the histories built later: `resume`, `/new` and
/// `/compact` all start over with it.
pub(crate) fn note_sandbox(text: Option<String>) {
    if let Some(text) = text {
        let _ = SANDBOX_NOTE.set(text);
    }
}

/// The sandbox's caveat, when startup recorded one.
fn sandbox_note() -> Option<&'static str> {
    SANDBOX_NOTE.get().map(String::as_str)
}

/// Whether the line loop is done: nothing a finished turn handed back, and no
/// input thread left to send another line.
fn done(pending: &VecDeque<String>, input_ended: bool) -> bool {
    pending.is_empty() && input_ended
}

impl Session {
    /// One line at a time from a terminal we own. Keys arrive on the channel, so
    /// a turn in flight never blocks the prompt.
    fn run_interactive(mut self, start: startup::StartLog) -> Result<(), String> {
        let mut screen = ui::Screen::new().map_err(|e| format!("cannot take the terminal: {e}"))?;
        screen.splash(start.lines());
        screen.set_explore(self.mode.explore());
        let menu = Rc::new(RefCell::new(self.snapshot()));
        screen.set_slash_completer({
            let menu = Rc::clone(&menu);
            move |line, cursor| slash::complete(line, cursor, &menu.borrow())
        });
        self.show_row(&mut screen);
        screen.set_history(state::read_history(&self.state.cwd));
        screen.set_completer(complete::paths);
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (input, keys) = spawn_keys(tx.clone(), stop.clone());
        // A start that just wrote the config has picked no model: the first
        // thing asked is which, and it becomes the default for every directory.
        if self.setup {
            self.browse_models(&mut screen, &rx, "", Scope::Global);
        }
        self.ensure_shape(&mut Console::Screen {
            screen: &mut screen,
            rx: &rx,
        });
        self.refresh_menu(&menu);
        // The directory's recent sessions are a chooser, not a printout: the
        // list can be walked with the arrows and vanishes when typing starts.
        if !self.startup.is_empty() {
            let rows = self.startup.iter().map(session_row).collect();
            screen.set_menu(
                "Resume a session (↑↓ · Enter), or type to start a new one",
                rows,
                true,
            );
        }

        // A line submitted mid-turn arrives here when the turn could not take
        // it: a command, which needs the session and the screen, or a request
        // that missed every round boundary. It is dispatched exactly like a
        // line typed while idle, which is why slash commands are handled in
        // this loop and not only where they are parsed.
        let mut pending: VecDeque<String> = VecDeque::new();
        loop {
            crate::signals::exit_if_requested();
            let mut changed = self.poll_naming(Some(&mut screen));
            changed |= self.poll_joining(Some(&mut screen));
            if changed {
                self.refresh_menu(&menu);
            }
            let (line, was_queued, note) = match pending.pop_front() {
                Some(line) => (line, true, false),
                // A line a finished turn handed back is still the user's; the
                // prompt is only reached while input is still there, and a
                // turn or a command that consumed the `Eof` event must not
                // leave the loop waiting for a key no thread can send.
                None if done(&pending, input.load(Ordering::SeqCst)) => break,
                None => {
                    // The title request lands while this loop blocks on keys:
                    // the idle tick applies it and repaints the row.
                    let mut idle = |screen: &mut ui::Screen| {
                        let mut changed = self.poll_naming(Some(screen));
                        changed |= self.poll_joining(Some(screen));
                        if changed {
                            self.refresh_menu(&menu);
                        }
                    };
                    match readline(&mut screen, &rx, &mut idle) {
                        Some(Input::Line(line)) => {
                            // Remembered before it is dispatched, so a command
                            // is a step like a request.
                            self.keep_history(&line);
                            (line, false, false)
                        }
                        // A `[bg]` note is the harness's, not the user's:
                        // it is neither remembered nor echoed as a typed line.
                        Some(Input::Note(note)) => (note, false, true),
                        Some(Input::Explore) => {
                            self.toggle_explore(&mut Console::Screen {
                                screen: &mut screen,
                                rx: &rx,
                            });
                            self.refresh_menu(&menu);
                            continue;
                        }
                        Some(Input::Menu(index)) => {
                            let Some(meta) = self.startup.get(index).cloned() else {
                                continue;
                            };
                            screen.clear_menu(false);
                            self.startup.clear();
                            if let Err(e) = self.resume(&meta.id, Some(&mut screen)) {
                                screen.error(&format!("axe: {e}\n"));
                            }
                            self.refresh_menu(&menu);
                            continue;
                        }
                        Some(Input::Cancel) => {
                            self.startup.clear();
                            continue;
                        }
                        // No chooser is open here: the startup list closes the
                        // moment a key is typed, so a Delete has nothing to take.
                        Some(Input::Delete) => continue,
                        // Ctrl-C: the line is gone from the prompt and stays a
                        // history step, so it is remembered where the next
                        // start reads it from.
                        Some(Input::Dropped) => {
                            self.keep_dropped(&mut screen);
                            continue;
                        }
                        // No chooser here: the startup list closes the moment a
                        // key is typed, so a Submit always commits.
                        Some(Input::Query(_)) => continue,
                        None => break,
                    }
                }
            };
            // A committed line is echoed by `readline`; a queued one was not.
            // A note is the harness's, not the user's, and the transcript
            // shows only what the model answers it with: a task's end is
            // silence until the model says otherwise.
            if was_queued {
                screen.echo_user(&line);
                self.remember(&line, &mut screen);
            }
            let cmd = self.dispatch(
                &line,
                &mut Console::Screen {
                    screen: &mut screen,
                    rx: &rx,
                },
            );
            self.refresh_menu(&menu);
            match cmd {
                Cmd::Exit => break,
                Cmd::Continue => {}
                Cmd::Turn(input) => {
                    // A `/thoughts` still waiting here took effect when it was
                    // typed; only its notice and its write are behind.
                    let flips = pending
                        .iter()
                        .filter(|line| matches!(parse_command(line), Command::Thoughts))
                        .count();
                    let owed = flips % 2 == 1;
                    pending.extend(self.messages_turn(
                        &input,
                        owed,
                        note,
                        &tx,
                        &rx,
                        &mut screen,
                    )?);
                }
                Cmd::Shell(command) => pending.extend(self.shell(&command, &mut screen, &rx)),
                Cmd::Compact => pending.extend(self.compact(&mut Console::Screen {
                    screen: &mut screen,
                    rx: &rx,
                })),
            }
            self.flush_warnings(Some(&mut screen));
            // Ctrl-D met work running: the work is over, and so is the session.
            if self.ended {
                break;
            }
        }
        self.finalize_session();
        self.flush_warnings(Some(&mut screen));
        // The key thread must not eat the shell's keys after the screen goes.
        stop.store(true, Ordering::SeqCst);
        let _ = keys.join();
        screen.close();
        Ok(())
    }

    /// No tty: the kernel edits the line and the turn prints as it streams.
    /// Nothing is printed to ask for a line — the input is a pipe, and stdout
    /// belongs to the answers.
    fn run_piped(mut self) -> Result<(), String> {
        // `--prompt`: one request, answered, done. The text is the whole
        // message — its newlines are its own, and no part of it is parsed as a
        // command, which is what a child session of an `agent` call needs and
        // what a user asking one question of a pipe expects.
        if let Some(prompt) = self.one.take() {
            let cancel = http::Cancel::new();
            let mut sink = PlainSink::flush_top().with_thoughts(self.state.thoughts);
            self.record(json!({ "role": "user", "content": prompt }));
            if let Err(e) = self.turn(&mut sink, &cancel, false) {
                crate::text::warn(&e);
            }
            self.finalize_session();
            self.flush_warnings(None);
            return Ok(());
        }
        // Whether the answer is the run's first block: it then starts at the
        // top of stdout. Any other line may have printed, and closes the
        // question — a command, a `!cmd`, a blank line no one can see.
        let mut opening = true;
        let mut exited = false;
        while let Some(line) = ui::cooked_line() {
            crate::signals::exit_if_requested();
            self.poll_joining(None);
            let cmd = match line.trim() {
                "" => Cmd::Continue,
                _ => self.dispatch(&line, &mut Console::Stdout),
            };
            let turning = matches!(&cmd, Cmd::Turn(_));
            match cmd {
                Cmd::Exit => {
                    exited = true;
                    break;
                }
                Cmd::Continue => {}
                Cmd::Turn(input) => {
                    let mut sink = if std::mem::take(&mut opening) {
                        PlainSink::flush_top()
                    } else {
                        PlainSink::default()
                    }
                    .with_thoughts(self.state.thoughts);
                    // The same trigger the interactive loop runs: a piped run
                    // gets the compaction before the request, not an error.
                    self.auto_compact(&input, &mut Console::Stdout);
                    let cancel = http::Cancel::new();
                    self.record(json!({ "role": "user", "content": input }));
                    // No naming request: a piped run is over when its answer
                    // is, and the session takes its first request as its title
                    // when it is finalized.
                    if let Err(e) = self.turn(&mut sink, &cancel, false) {
                        crate::text::warn(&e);
                    }
                    self.piped_notes(false);
                }
                Cmd::Shell(command) => {
                    // The user's own shell, and the same line and glyph the
                    // screen draws: `!cmd` is never confined, so the line is
                    // the unconfined color.
                    let mut console = Console::Stdout;
                    let result = self.run_shell(&command);
                    console.output(&format!("{}\n", plain_rows(&shell_echo(&command, &result))));
                    console.output(body(&result));
                }
                Cmd::Compact => {
                    self.compact(&mut Console::Stdout);
                }
            }
            if !turning {
                opening = false;
            }
            self.flush_warnings(None);
        }
        // `/exit` is the user ending the run: no turn after it.
        if !exited {
            self.piped_notes(true);
        }
        self.finalize_session();
        self.flush_warnings(None);
        Ok(())
    }

    /// A `[bg]` note is the harness's, not the user's: a task's end, and the
    /// turn it asks for. Piped has no prompt for it to wake, so the run hands
    /// it over here — what has arrived after a turn, and with `block` the
    /// reports still owed when the input is over.
    fn piped_notes(&mut self, block: bool) {
        loop {
            let note = if block {
                crate::tools::await_note()
            } else {
                crate::tools::take_note()
            };
            let Some(note) = note else { break };
            self.auto_compact(&note, &mut Console::Stdout);
            let cancel = http::Cancel::new();
            let mut sink = PlainSink::default().with_thoughts(self.state.thoughts);
            self.record(json!({ "role": "user", "content": note }));
            if let Err(e) = self.turn(&mut sink, &cancel, true) {
                crate::text::warn(&e);
            }
            self.flush_warnings(None);
        }
    }

    /// Persist a message and add it to the history. Mode notes stay out: the
    /// mode is state, and resume writes the current one.
    fn record(&mut self, message: Value) {
        if let Some(store) = self.store.as_mut() {
            store.record(&message);
        }
        self.messages.push(message);
    }

    fn warn(&mut self, text: String) {
        if self.warning.is_none() {
            self.warning = Some(text);
        }
    }

    /// A line that reached the model or the shell from a turn's queue. The
    /// idle prompt remembers its own as it commits it; a queued line was
    /// taken, not committed, so its memory is owed here. One place per line: a
    /// line the turn read never comes back through the loop, and one handed
    /// back never passed `took`.
    fn remember(&mut self, line: &str, screen: &mut ui::Screen) {
        self.keep_history(line);
        screen.remember(line);
    }

    /// Render the first pending warning at a safe point: the screen when there
    /// is one, stderr when the run is piped.
    fn flush_warnings(&mut self, screen: Option<&mut ui::Screen>) {
        if let Some(text) = self.store.as_mut().and_then(|store| store.take_warning()) {
            self.warn(text);
        }
        let Some(text) = self.warning.take() else {
            return;
        };
        match screen {
            Some(screen) => screen.error(&format!("axe: {text}\n")),
            None => crate::text::warn(&text),
        }
    }

    fn spec(&self) -> String {
        format!("{}/{}", self.providers[self.provider].name, self.model)
    }

    /// What an `agent` call hands its child when it names neither: this
    /// session's model and thinking level, kept where a tool can read them.
    fn hand_over(&self) {
        tools::set_agent_model(Some(self.spec()));
        tools::set_agent_thinking(self.thinking.clone());
    }

    /// Switch model: reset the fill count, remember the level for the new
    /// `provider/id` (this directory, then the state root's default, then the
    /// config), persist the selection under `scope`, and return the new info
    /// row.
    fn set_model(&mut self, provider: usize, id: String, scope: Scope) -> Vec<(ui::Info, String)> {
        self.provider = provider;
        self.model = id;
        // The count belonged to the old model's window.
        self.forget_count();
        let spec = self.spec();
        let defaults = self.defaults();
        self.thinking = level_of(&self.state, &defaults, &self.cfg_thinking, &spec);
        self.refresh_shape();
        // An `agent` call that names neither follows the selection, and the
        // shape settles the level: the hand-over is after it, or a level the
        // catalog defaults would never reach a child.
        self.hand_over();
        match scope {
            Scope::Dir => {
                self.state.set_model(&spec);
                if let Err(e) = self.save_state() {
                    self.warn(format!("state: {e}"));
                }
            }
            // A global default only reaches a directory that pins no model, so
            // this one's pin goes: otherwise the new default would never apply
            // here and the command would read as a no-op.
            Scope::Global => {
                let mut defaults = self.defaults();
                defaults.model = Some(spec);
                match self.save_defaults(&defaults) {
                    Err(e) => self.warn(e),
                    Ok(()) => {
                        if self.state.model.take().is_some() {
                            if let Err(e) = self.save_state() {
                                self.warn(format!("state: {e}"));
                            }
                        }
                    }
                }
            }
        }
        self.info()
    }

    /// Apply a model choice and say so: the info row, and the line the
    /// transcript keeps.
    /// The directory's state file, when the run keeps state: `--no-session`
    /// keeps nothing under the state tree, so a pick lives in memory only.
    fn save_state(&mut self) -> Result<(), String> {
        if self.no_session {
            return Ok(());
        }
        self.state.save()
    }

    /// The global defaults, under the same rule as `save_state`.
    fn save_defaults(&self, defaults: &state::Defaults) -> Result<(), String> {
        if self.no_session {
            return Ok(());
        }
        state::save_default(defaults)
    }

    /// The prompt history line, under the same rule.
    fn keep_history(&mut self, line: &str) {
        if self.no_session {
            return;
        }
        if let Err(e) = state::append_history(&self.state.cwd, line) {
            self.warn(format!("history: {e}"));
        }
    }

    /// Write the lines Ctrl-C settled and no one has written down yet. The
    /// screen saw the key wherever the prompt was live — idle, mid-turn,
    /// behind a `!cmd` — so it holds them until a session can write them.
    fn keep_dropped(&mut self, screen: &mut ui::Screen) {
        for line in screen.take_dropped() {
            self.keep_history(&line);
        }
    }

    fn choose_model(&mut self, provider: usize, id: String, scope: Scope, console: &mut Console) {
        let info = self.set_model(provider, id, scope);
        console.output(&format!("{}\n", ui::info_text(&info)));
        console.info(info);
        if scope == Scope::Global {
            console.output(&format!(
                "◦ Default model: {} (a directory without one starts here)\n",
                self.spec()
            ));
        }
    }

    /// Apply a thinking level and remember it: for this directory's `provider/
    /// id`, or for the default every directory that remembers none follows.
    fn choose_level(&mut self, level: String, scope: Scope, console: &mut Console) {
        self.thinking = Some(level.clone());
        self.hand_over();
        console.info(self.info());
        let spec = self.spec();
        let saved = match scope {
            Scope::Dir => {
                self.state.set_thinking(&spec, level.as_str());
                self.save_state()
            }
            // A global level only reaches a directory that remembers none for
            // this `provider/id`, so this one's goes: otherwise the default
            // would never apply here and the command would read as a no-op.
            Scope::Global => {
                let mut defaults = self.defaults();
                defaults.set_thinking(&spec, level.as_str());
                self.save_defaults(&defaults).and_then(|()| {
                    if self.state.thinking_for(&spec).is_some() {
                        self.state.thinking.retain(|(s, _)| s != &spec);
                        self.save_state()
                    } else {
                        Ok(())
                    }
                })
            }
        };
        if let Err(e) = saved {
            self.warn(format!("state: {e}"));
        }
        self.report_thinking(scope, self.thinking.as_deref(), console);
    }

    /// What `/thinking` prints, for a level just set and one already in force
    /// alike: the level in that scope and the levels the model offers.
    fn report_thinking(&self, scope: Scope, level: Option<&str>, console: &mut Console) {
        let levels =
            level_names(&self.providers[self.provider].cfg, self.shape.as_ref()).join(", ");
        let level = level.unwrap_or("default (not set)");
        let line = match scope {
            Scope::Dir => format!("Thinking: {level}"),
            Scope::Global => {
                format!("◦ Default thinking: {level} (a directory without one starts here)")
            }
        };
        console.output(&format!("{line}\nLevels: {levels}\n"));
    }

    /// Recompute the catalog shape for the current model and settle the level
    /// against it. A provider with its own `thinking` table is left alone.
    /// The global defaults, with the line a broken file deserves shown where
    /// output belongs: a warning from inside `state.rs` would write to stderr
    /// under a live screen.
    fn defaults(&mut self) -> state::Defaults {
        let (defaults, warning) = state::load_default_noted();
        if let Some(warning) = warning {
            self.warn(warning);
        }
        defaults
    }

    fn refresh_shape(&mut self) {
        if !self.providers[self.provider].cfg.thinking.is_empty() {
            self.shape = None;
            self.conflicts.clear();
            return;
        }
        let spec = self.spec();
        let saved = self.defaults().shape_for(&spec);
        let resolution = catalog::resolve(
            &self.providers[self.provider].cfg,
            &self.model,
            saved.as_ref(),
        );
        match resolution {
            catalog::Resolution::Shape(shape) => {
                self.shape = Some(shape);
                self.conflicts.clear();
            }
            catalog::Resolution::Conflict(shapes) => {
                self.shape = Some(catalog::union(&shapes));
                self.conflicts = shapes;
            }
            catalog::Resolution::None => {
                self.shape = None;
                self.conflicts.clear();
            }
        }
        self.thinking = settle_level(
            &self.providers[self.provider].cfg,
            self.shape.as_ref(),
            self.thinking.take(),
        );
    }

    /// Settle a model whose id has disagreeing catalog shapes: ask on a screen
    /// (remembering the pick globally), union when nobody can be asked.
    fn ensure_shape(&mut self, console: &mut Console) {
        if self.conflicts.is_empty() || !self.providers[self.provider].cfg.thinking.is_empty() {
            return;
        }
        let shapes = std::mem::take(&mut self.conflicts);
        let spec = self.spec();
        match console {
            Console::Screen { screen, rx } => {
                let items: Vec<(String, String)> = shapes
                    .iter()
                    .enumerate()
                    .map(|(at, shape)| (at.to_string(), shape.label()))
                    .collect();
                let picked = choose(
                    screen,
                    rx,
                    &Chooser {
                        title: "Thinking levels for this model",
                        verb: "narrow",
                        query: "",
                        on: None,
                        remove: None,
                    },
                    |query| narrow(&items, query),
                );
                let chosen = picked
                    .and_then(|at| at.parse::<usize>().ok())
                    .and_then(|at| shapes.get(at).cloned());
                if let Some(shape) = chosen {
                    let mut defaults = self.defaults();
                    defaults.set_shape(&spec, &shape);
                    if let Err(e) = self.save_defaults(&defaults) {
                        self.warn(e);
                    }
                    self.shape = Some(shape);
                } else {
                    self.shape = Some(catalog::union(&shapes));
                }
            }
            Console::Stdout => {
                self.shape = Some(catalog::union(&shapes));
                crate::text::warn(&format!(
                    "{spec}: its thinking levels differ across providers; using their union"
                ));
            }
        }
        self.thinking = settle_level(
            &self.providers[self.provider].cfg,
            self.shape.as_ref(),
            self.thinking.take(),
        );
        // The picked shape settled the level, so an `agent` call follows it.
        self.hand_over();
    }

    fn finalize_session(&mut self) {
        if let Some(store) = self.store.as_mut() {
            store.finalize(self.messages.conversation());
        }
    }

    /// What the session being left owns beyond its history: its title request
    /// stops, and its background tasks are killed with it, so nothing the old
    /// session started outlives it or talks into the next one.
    fn leave_session(&mut self) {
        if let Some(naming) = self.naming.take() {
            naming.cancel.cancel();
        }
        tools::end_session();
    }

    /// The provider's affinity token follows the conversation. A resumed
    /// session must keep its own, or the provider starts a cold one. The body
    /// field a provider routes its cache by carries the same id.
    fn set_session_header(&mut self) {
        let sid = self.sid.clone();
        for provider in &mut self.providers {
            if let (Some(field), Some(fields)) = (
                provider.cfg.session_field.as_deref(),
                provider.fields.as_object_mut(),
            ) {
                fields.insert(field.to_string(), json!(sid));
            }
            let Some(name) = provider.cfg.session_header.clone() else {
                continue;
            };
            let mut found = false;
            for (key, value) in &mut provider.headers {
                if *key == name {
                    *value = sid.clone();
                    found = true;
                }
            }
            if !found {
                provider.headers.push((name, sid.clone()));
            }
        }
    }

    /// Load a stored session into this one. The current system prompt stays:
    /// instructions are current, history is history.
    fn resume(&mut self, id: &str, screen: Option<&mut ui::Screen>) -> Result<String, String> {
        let dir = self
            .store
            .as_ref()
            .map(|store| store.dir.clone())
            .ok_or_else(|| "no working directory to keep sessions in".to_string())?;
        let mut meta = sessions::Meta::load(&dir, id)?;
        let mut warnings = Vec::new();
        let body = sessions::load_body(&dir, &mut meta, &mut warnings)?;
        let messages = body.messages;
        // Selecting a session is activity: it moves to the top of the listing
        // and is not re-archived on the next start. A read-only state directory
        // must not make the history unreadable.
        meta.updated = sessions::now();
        if let Err(e) = meta.save(&dir) {
            warnings.push(format!("session meta: {e}"));
        }
        let title = session_title(&meta);
        let store = Store::resumed(dir, meta)?;
        // The session being left is closed like `/new` closes it: a title the
        // model never gave falls back to its first request.
        self.finalize_session();
        self.leave_session();

        self.messages.restart(self.mode, sandbox_note(), messages);
        self.sid = id.to_string();
        self.store = Some(store);
        self.forget_count();
        self.set_session_header();

        if let Some(screen) = screen {
            for warning in warnings {
                screen.error(&format!("axe: {warning}\n"));
            }
            screen.output(&format!("◦ Resumed: {title}\n"));
            self.replay(screen, &body.subagents);
            self.show_row(screen);
        } else {
            for warning in warnings {
                crate::text::warn(&warning);
            }
        }
        Ok(title)
    }

    /// Put the loaded conversation back on screen. Only the tail is drawn: the
    /// model has all of it, and a long session must not bury the prompt in
    /// scrollback. Tool calls carry their recorded outcome.
    fn replay(&self, screen: &mut ui::Screen, subagents: &[serde_json::Value]) {
        let history = self.messages.conversation();
        let mut results: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
        for message in history {
            if message["role"].as_str() != Some("tool") {
                continue;
            }
            if let (Some(id), Some(content)) = (
                message["tool_call_id"].as_str(),
                message["content"].as_str(),
            ) {
                results.insert(id, content);
            }
        }
        let runs: std::collections::HashMap<&str, tools::AgentRun> = subagents
            .iter()
            .filter_map(|record| {
                let id = record["tool_call_id"].as_str()?;
                Some((id, tools::AgentRun::from_record(record)?))
            })
            .collect();

        let start = history.len().saturating_sub(100);
        if start > 0 {
            screen.output(&format!("◦ {start} earlier messages\n"));
        }
        for message in &history[start..] {
            match message["role"].as_str() {
                Some("user") => {
                    if let Some(text) = message["content"].as_str() {
                        // The compaction summary is the session's own record
                        // of what it carries, not something the user said. It
                        // was printed when it was made, under the notice that
                        // records it; a resume starts from it without printing
                        // it again.
                        if !text.starts_with(COMPACT_NOTE) {
                            screen.echo_user(text);
                        }
                    }
                }
                Some("assistant") => {
                    if self.state.thoughts {
                        if let Some(text) = message["reasoning_content"].as_str() {
                            screen.thought(text);
                        }
                    }
                    if let Some(text) = message["content"].as_str() {
                        if !text.trim().is_empty() {
                            screen.text(text);
                            screen.flush();
                        }
                    }
                    let Some(calls) = message["tool_calls"].as_array() else {
                        continue;
                    };
                    for call in calls {
                        let call = api::ToolCall {
                            id: call["id"].as_str().unwrap_or("").to_string(),
                            name: call["function"]["name"].as_str().unwrap_or("").to_string(),
                            arguments: call["function"]["arguments"]
                                .as_str()
                                .unwrap_or("")
                                .to_string(),
                        };
                        let result = results.get(call.id.as_str()).copied().unwrap_or("");
                        // A child session's record carries its own rows and
                        // what a click opens; every other call is drawn from
                        // the call and its result.
                        let (call_rows, payloads) = match runs.get(call.id.as_str()) {
                            Some(run) => (render::agent_rows(run), render::agent_opens(run)),
                            None => {
                                // The log keeps no mode: today's would claim a
                                // confinement the call may not have run under.
                                let rows = call_rows(&call, None, Some(result));
                                let payloads = opens(&call, &rows, result);
                                (rows, payloads)
                            }
                        };
                        let rows = marked(call_rows, mark(&call.name, result));
                        screen.insert_opens(
                            rows.iter().map(|row| line_of(row)).collect(),
                            payloads.rows,
                            ui::Block::Tool,
                        );
                        if failed(&call.name, result) {
                            screen.fail_open(&detail(result), payloads.error);
                        }
                    }
                }
                _ => {}
            }
        }
        screen.set_status("");
    }

    /// `/new`: finalize what is open, then start with a clean history. The id
    /// and the provider token change together.
    fn new_session(&mut self, screen: Option<&mut ui::Screen>) {
        self.finalize_session();
        let sid = session_id();
        let dir = self.store.as_ref().map(|store| store.dir.clone());
        if let Some(dir) = dir {
            self.store = Some(Store::fresh(dir, &sid));
        }
        self.leave_session();
        // A session begins read-only: the mode is set before the history is
        // rebuilt, so its base note is the one in force and no second note
        // records a flip the user never made.
        self.mode = tools::Mode::Explore;
        self.messages.restart(self.mode, sandbox_note(), Vec::new());
        self.sid = sid;
        self.picks.clear();
        self.forget_count();
        self.set_session_header();
        if let Some(screen) = screen {
            screen.reset();
            self.show_row(screen);
        }
    }

    /// A generated title is attempted once, after the first answer exists.
    fn may_name(&self) -> bool {
        let Some(store) = &self.store else {
            return false;
        };
        let Some(meta) = &store.meta else {
            return false;
        };
        meta.title.is_empty()
            && !store.naming_tried
            && summary::naming_excerpt(self.messages.conversation()).is_some()
    }

    /// Start the title request off the UI thread. The prompt stays live; the
    /// result is applied at the next idle poll. Piped runs never name: they
    /// would wait on a second request after their answer.
    fn start_naming(&mut self) {
        if !self.may_name() {
            return;
        }
        let Some((user, assistant)) = summary::naming_excerpt(self.messages.conversation()) else {
            return;
        };
        if let Some(store) = self.store.as_mut() {
            store.naming_tried = true;
        }
        let provider = self.providers[self.provider].clone();
        let model = self.model.clone();
        let level = self.thinking.clone();
        let shape = self.shape.clone();
        let fallback = sessions::fallback(self.messages.conversation());
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(http::Cancel::new());
        let request_cancel = Arc::clone(&cancel);
        thread::spawn(move || {
            let named = title_request(
                &provider,
                &model,
                shape.as_ref(),
                level.as_deref(),
                &user,
                &assistant,
                &request_cancel,
            )
            .as_deref()
            .and_then(summary::parse_naming)
            .unwrap_or(fallback);
            let _ = tx.send(Some(named));
        });
        self.naming = Some(Naming { rx, cancel });
    }

    /// Apply a finished background title, if one is ready. A title is metadata;
    /// waiting for the next key is enough and never blocks the prompt.
    fn poll_naming(&mut self, mut screen: Option<&mut ui::Screen>) -> bool {
        let Some(received) = self.naming.as_ref().map(|naming| naming.rx.try_recv()) else {
            return false;
        };
        match received {
            Ok(Some((title, summary))) => {
                self.naming = None;
                if !title.is_empty() {
                    if let Some(store) = self.store.as_mut() {
                        store.set_title(&title, &summary);
                    }
                }
                // The title is part of the selection row: marking it is
                // enough, the idle tick repaints.
                if let Some(screen) = screen.as_deref_mut() {
                    self.show_row(screen);
                }
                self.flush_warnings(screen);
                true
            }
            Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {
                self.naming = None;
                false
            }
            Err(mpsc::TryRecvError::Empty) => false,
        }
    }

    /// Take the providers that answered after the start: one that has models
    /// joins `/model`, one that failed says why, each as one line where the
    /// transcript is now.
    fn poll_joining(&mut self, mut screen: Option<&mut ui::Screen>) -> bool {
        let Some(joining) = self.joining.as_mut() else {
            return false;
        };
        let landed = joining.take();
        if joining.done() {
            self.joining = None;
        }
        let changed = !landed.is_empty();
        for (name, result) in landed {
            match result {
                Ok(provider) => {
                    if let Some(screen) = screen.as_deref_mut() {
                        screen.output(&format!("{}\n", startup::count_line(&provider)));
                    }
                    self.providers.push(provider);
                }
                Err(why) => {
                    let line = format!("{}: {}\n", strip_control(&name), strip_control(&why));
                    match screen.as_deref_mut() {
                        Some(screen) => screen.error(&line),
                        None => crate::text::err(&line),
                    }
                }
            }
        }
        changed
    }

    /// `/sessions`: a chooser over this directory's sessions. Typing becomes a
    /// search, Enter on an empty line resumes the selected row, Esc closes.
    fn browse_sessions(&mut self, screen: &mut ui::Screen, rx: &Receiver<Event>, query: &str) {
        if self.state.cwd.as_os_str().is_empty() {
            screen.error("axe: sessions need a working directory\n");
            return;
        }
        let metas = sessions::list(&self.state.cwd);
        if metas.is_empty() {
            screen.output(NO_SESSIONS);
            return;
        }
        // The bodies are read once for the whole chooser: every submitted
        // query searches the same corpus, whose hits name the rows it was
        // built from.
        let corpus = sessions::Corpus::new(&self.state.cwd, &metas);
        // What Delete took out: the corpus still holds it, so the hits it
        // answers with are filtered here.
        let gone = std::cell::RefCell::new(Vec::<String>::new());
        // The live session is the one being written: it is not the chooser's
        // to remove.
        let live = self.sid.clone();
        let cwd = &self.state.cwd;
        let erase = |id: &str| -> Result<(), String> {
            if id == live {
                return Err("the live session cannot be deleted".to_string());
            }
            sessions::remove(cwd, id)?;
            gone.borrow_mut().push(id.to_string());
            Ok(())
        };
        let Some(id) = choose(
            screen,
            rx,
            &Chooser {
                title: "Sessions",
                verb: "search",
                query,
                on: None,
                remove: Some(&erase),
            },
            |query| {
                let gone = gone.borrow();
                hit_rows(&metas, corpus.search(query))
                    .into_iter()
                    .filter(|(id, _)| !gone.contains(id))
                    .collect()
            },
        ) else {
            return;
        };
        if let Err(e) = self.resume(&id, Some(screen)) {
            screen.error(&format!("axe: {e}\n"));
        }
    }

    /// `/model`: a chooser over every provider's models, opened on the one in
    /// use. Typing narrows the list, Enter switches, Esc closes. The pick
    /// becomes the selection `scope` names.
    fn browse_models(
        &mut self,
        screen: &mut ui::Screen,
        rx: &Receiver<Event>,
        query: &str,
        scope: Scope,
    ) {
        let items: Vec<(String, String)> = self
            .providers
            .iter()
            .flat_map(|provider| {
                provider.models.iter().map(move |model| {
                    let spec = format!("{}/{}", provider.name, model.id);
                    let row = match model.context {
                        Some(ctx) => format!("{spec}  ({} context)", startup::scaled(ctx)),
                        None => spec.clone(),
                    };
                    (spec, row)
                })
            })
            .collect();
        let header = match scope {
            Scope::Dir => "Models",
            Scope::Global => "Default model",
        };
        let on = self.spec();
        let Some(picked) = choose(
            screen,
            rx,
            &Chooser {
                title: header,
                verb: "narrow",
                query,
                on: Some(&on),
                remove: None,
            },
            |query| narrow(&items, query),
        ) else {
            return;
        };
        let Some((provider, id)) = find(&self.providers, &picked) else {
            return;
        };
        let mut console = Console::Screen { screen, rx };
        self.choose_model(provider, id, scope, &mut console);
    }

    /// The no-tty form: a numbered list, and a number to resume. A search
    /// replaces the list, so the numbers always refer to what was last shown.
    fn list_piped(&mut self, arg: &str) {
        if self.state.cwd.as_os_str().is_empty() {
            crate::text::warn("sessions need a working directory");
            return;
        }
        if let Ok(number) = arg.parse::<usize>() {
            let Some(id) = number
                .checked_sub(1)
                .and_then(|at| self.picks.get(at))
                .cloned()
            else {
                crate::text::warn(&format!("no session #{number}; run /sessions first"));
                return;
            };
            match self.resume(&id, None) {
                Ok(title) => crate::text::out(&format!("◦ Resumed: {}\n", terminal_text(&title))),
                Err(e) => crate::text::warn(&e),
            }
            return;
        }

        let all = sessions::list(&self.state.cwd);
        if all.is_empty() {
            crate::text::out(NO_SESSIONS);
            self.picks.clear();
            return;
        }
        let selected = session_rows(&self.state.cwd, &all, arg);
        if selected.is_empty() {
            crate::text::out(&format!("no sessions match {:?}\n", arg.trim()));
            self.picks.clear();
            return;
        }
        self.picks = selected.iter().map(|(id, _)| id.clone()).collect();
        for (at, (_, row)) in selected.iter().enumerate() {
            crate::text::out(&format!("{:>2}) {}\n", at + 1, terminal_text(row)));
        }
        // The numbers are useless without the line that says what to do with
        // one, and a run without a terminal cannot arrow its way out.
        crate::text::out("resume with /sessions <n>, or search with /sessions <query>\n");
    }

    /// The live region's last row: what this session is pointed at, how much of
    /// the window it has filled, and the mode when that changes the tool set.
    /// One piece per thing, so the screen can color each on its own. The
    /// directory is the one piece the screen lifts to the row's left end, and
    /// the session's name is not a piece at all: it follows the directory.
    fn info(&self) -> Vec<(ui::Info, String)> {
        self.info_in(self.mode)
    }

    /// Put the session's name and info pieces on the live row: the name is the
    /// status row's left half, the pieces fill its right.
    fn show_row(&self, screen: &mut ui::Screen) {
        screen.set_name(self.title().as_deref().unwrap_or(""));
        screen.set_info(self.info());
    }

    /// The row as it reads in `mode`: a switch pressed while work runs shows
    /// at once, before the session takes it.
    fn info_in(&self, mode: tools::Mode) -> Vec<(ui::Info, String)> {
        let mut parts = Vec::new();
        // Where it runs, then what it talks to: the directory is the session's
        // own setting and sits left of the model it names. A session with no
        // working directory has nothing to say here.
        let dir = dir_label(&self.state.cwd);
        if !dir.is_empty() {
            parts.push((ui::Info::Dir, dir));
        }
        parts.push((
            ui::Info::Selection,
            place(&self.providers, self.provider, &self.model),
        ));
        parts.push((ui::Info::Level, level(&self.thinking)));
        let (fill, fullness) = self.fill();
        parts.push((ui::Info::Fill(fullness), fill));
        // The cache sits right behind the window it is measured against, so a
        // narrow row keeps the pair and gives up the rate first.
        if let Some(cache) = self.cache() {
            parts.push(cache);
        }
        if mode.explore() {
            parts.push((ui::Info::Mode, "read-only".to_string()));
        }
        if let Some(speed) = self.speed {
            parts.push((ui::Info::Speed, format!("{speed:.0} t/s")));
        }
        parts
    }

    /// The mode the prompt shows while work runs, starting from the session's.
    fn shown(&self) -> Shown {
        Shown::new(
            self.mode.explore(),
            [
                self.info_in(tools::Mode::Normal),
                self.info_in(tools::Mode::Explore),
            ],
        )
    }

    /// The session's name, on the bottom left of the live row: the generated
    /// title, or, until the model has named the session, the first request —
    /// what `finalize` would write at the end.
    fn title(&self) -> Option<String> {
        if let Some(meta) = self.store.as_ref().and_then(|store| store.meta.as_ref()) {
            let title = meta.title.trim();
            if !title.is_empty() {
                return Some(title.to_string());
            }
        }
        // Live, not written: the sidecar keeps the generated title's place.
        let (provisional, _) = sessions::fallback(self.messages.conversation());
        Some(provisional).filter(|title| !title.is_empty())
    }

    /// Used and total tokens, with the percentage between them. The provider's
    /// own count when the last turn reported one, a character estimate
    /// otherwise; no percentage when the model does not say how big its window
    /// is. The second value is how full the window is, the gauge the info row
    /// colors: without a count there is nothing to measure.
    fn fill(&self) -> (String, Option<u8>) {
        let used = self.used_tokens();
        match self.context() {
            Some(ctx) => (
                format!("{}/{} ({})", scaled(used), scaled(ctx), percent(used, ctx)),
                Some(fullness(used, ctx)),
            ),
            None => (scaled(used), None),
        }
    }

    /// The cache the last request measured, as a piece of its own: a narrow row
    /// gives it up whole instead of keeping it and cutting the rate.
    fn cache(&self) -> Option<(ui::Info, String)> {
        let text = match (self.cached, self.cache_write) {
            (0, 0) => return None,
            (cached, 0) => format!("{} cached", scaled(cached)),
            (0, write) => format!("{} written", scaled(write)),
            (cached, write) => format!("{} cached, {} written", scaled(cached), scaled(write)),
        };
        Some((ui::Info::Cache, text))
    }

    /// The request's size in tokens: the provider's count plus an estimate of
    /// what was appended since it, or a character estimate of the history and
    /// the tools when nothing was measured. The tools travel with every request
    /// and no message weighs them, so the estimate adds them.
    fn used_tokens(&self) -> u64 {
        match self.used {
            Some(measured) => measured + self.messages.bytes().saturating_sub(self.used_bytes) / 4,
            None => (self.messages.bytes() + tools::definitions_bytes()) / 4,
        }
    }

    /// Whether the next request would leave the answer no room: pi's trigger,
    /// measured where it can be and estimated where it cannot. The reserve is
    /// `COMPACT_RESERVE`, or the provider's `max_tokens` when that is larger;
    /// with no ceiling the provider's own default is unknown, so the reserve
    /// is a guess. No window reported, no trigger; a window smaller than the
    /// reserve keeps half of it free instead, so a small model is not
    /// compacted on every turn. `line`
    /// is the request about to be sent: it is not in the history yet, so it is
    /// not summarized, but it travels with the request and counts.
    fn over_threshold(&self, line: &str) -> bool {
        if !self.messages.answered() {
            return false;
        }
        let line = weight(&json!({ "role": "user", "content": line })) / 4;
        // A threshold the session was given replaces the window arithmetic,
        // window or no window: the user said where.
        if let Some(at) = self.compact_at() {
            return self.used_tokens() + line > at;
        }
        let Some(window) = self.context() else {
            return false;
        };
        let ceiling = self.providers[self.provider].cfg.max_tokens.unwrap_or(0);
        let reserve = config::COMPACT_RESERVE.max(ceiling).min(window / 2);
        self.used_tokens() + line + reserve > window
    }

    /// The session's own compaction threshold, when `/compact --at` set one.
    fn compact_at(&self) -> Option<u64> {
        self.store.as_ref().and_then(|store| store.compact_at())
    }

    /// Set (or clear) it on the session's sidecar.
    fn set_compact_at(&mut self, at: Option<u64>) -> Result<(), String> {
        let Some(store) = self.store.as_mut() else {
            return Err("no session state to keep the threshold in".to_string());
        };
        store.set_compact_at(at)
    }

    fn context(&self) -> Option<u64> {
        let models = &self.providers[self.provider].models;
        models.iter().find(|m| m.id == self.model)?.context
    }

    /// Set the mode. The prompt and the tool catalogue are fixed, so the mode
    /// is announced in the history: the model reads the note, and nothing
    /// before it is rewritten.
    fn set_mode(&mut self, mode: tools::Mode) {
        self.mode = mode;
        self.messages.push(mode_note(mode));
    }

    /// What `/provider` saved, applied to the providers this session holds: a
    /// provider that answered joins `/model` at once, and one that did not
    /// waits for the next start. The one in use is never edited or removed.
    fn apply_provider(&mut self, change: startup::Change) {
        let current = self.providers[self.provider].name.clone();
        let (gone, joined) = match change {
            startup::Change::Added(provider) => (None, provider),
            startup::Change::Edited { old, provider } => (Some(old), provider),
            startup::Change::Removed(name) => (Some(name), None),
        };
        if let Some(joining) = self.joining.as_mut() {
            for name in gone.iter().chain(joined.iter().map(|p| &p.name)) {
                joining.forget(name);
            }
        }
        if let Some(gone) = gone {
            self.providers.retain(|p| p.name != gone);
        }
        if let Some(provider) = joined {
            self.providers.retain(|p| p.name != provider.name);
            self.providers.push(provider);
        }
        if let Some(at) = self.providers.iter().position(|p| p.name == current) {
            self.provider = at;
        }
    }

    /// `/explore` and Shift+Tab share one path, so the prompt's box, the
    /// selection row and the transcript never disagree about the mode.
    fn toggle_explore(&mut self, console: &mut Console) {
        self.set_mode(self.mode.flip());
        self.announce_mode(console);
    }

    /// Show the mode now in force: the box and the info row, the line, and the
    /// MCP servers restarted under its rules.
    fn announce_mode(&mut self, console: &mut Console) {
        console.explore(self.mode.explore());
        console.info(self.info());
        console.output(mode_line(self.mode));
        // A running server cannot be narrowed or widened, so a mode change
        // restarts them under the new rules. The tool names stay what they
        // are. The row says so while it runs: a handshake can take seconds.
        let restarting = mcp::configured();
        if let (true, Some(screen)) = (restarting, console.screen()) {
            screen.set_status("Restarting MCP servers");
            screen.repaint();
        }
        let notices = mcp::restart(self.mode.explore());
        if let (true, Some(screen)) = (restarting, console.screen()) {
            screen.set_status("");
        }
        for line in notices {
            console.output(&format!("{line}\n"));
        }
    }

    /// What the slash menu offers now: model specs, the current model's
    /// thinking levels, skill names, and every configured MCP server with
    /// whether it is running. Pushed into the screen's shared snapshot whenever
    /// one of those changes.
    fn snapshot(&self) -> slash::Snapshot {
        let mut models = Vec::new();
        for provider in &self.providers {
            for model in &provider.models {
                models.push(format!("{}/{}", provider.name, model.id));
            }
        }
        slash::Snapshot {
            models,
            thinking: level_names(&self.providers[self.provider].cfg, self.shape.as_ref()),
            skills: self
                .skills
                .iter()
                .filter(|skill| safe_name(&skill.name))
                .map(|skill| skill.name.clone())
                .collect(),
            mcp: mcp::standing()
                .into_iter()
                .map(|(name, standing)| (name, matches!(standing, mcp::Standing::Loaded(_))))
                .collect(),
        }
    }

    fn refresh_menu(&self, menu: &Rc<RefCell<slash::Snapshot>>) {
        *menu.borrow_mut() = self.snapshot();
    }

    /// `/skills`: what was found, where it came from, and what the model sees.
    fn skill_listing(&self) -> String {
        let mut out = String::new();
        for skill in &self.skills {
            let reach = if skill.hidden {
                format!("only /skill:{} runs it", skill.name)
            } else {
                "the model can use it".to_string()
            };
            out.push_str(&format!(
                "{}  ({}; {reach})\n  {}\n  {}\n",
                skill.name,
                skill.scope.label(),
                skill.file.display(),
                skill.description
            ));
            if !skill.allowed_tools.is_empty() {
                out.push_str(&format!("  tools: {}\n", skill.allowed_tools.join(" ")));
            }
        }
        if out.is_empty() {
            // The empty list is the one place that has to say how a skill is
            // made, where axe looks, and that the start is when it is read.
            out.push_str(&format!(
                "no skills\n  \
                 project  .agents/skills/<name>/SKILL.md, in the repository\n  \
                 global   {}/skills/ and ~/.agents/skills/<name>/SKILL.md\n  \
                 name and description load at startup, the body on /skill:<name>\n",
                config::path()
                    .and_then(|p| p.parent().map(|dir| dir.display().to_string()))
                    .unwrap_or_else(|| ".".to_string())
            ));
        }
        // Names, descriptions and paths come from a repository: a terminal
        // must not interpret them.
        strip_control(&out)
    }

    /// `!cmd`: run it here, show it, and let the output join the history. No
    /// turn follows — the model sees it when the user next asks something.
    fn shell(
        &mut self,
        command: &str,
        screen: &mut ui::Screen,
        rx: &Receiver<Event>,
    ) -> Option<String> {
        // What is running, while it runs: the finished line appears below once
        // there is a result to put on it, the same way a tool call does.
        screen.set_status(&shell_status(command));
        screen.repaint();
        let cancel = http::Cancel::new();
        let args = json!({ "command": command }).to_string();
        let mut queued: Option<String> = None;
        let mut shown = self.shown();
        let mut ended = false;
        let result = thread::scope(|scope| {
            // `!cmd` is the user's own shell: explore mode does not confine
            // it, so the mode here is only about which tool set is offered.
            let handle =
                scope.spawn(|| tools::execute("bash", &args, &cancel, tools::Mode::Normal));
            let (joined, line) = pump(screen, rx, &cancel, handle, &mut shown, &mut ended);
            queued = line;
            joined.unwrap_or_else(|| "error: shell thread panicked".into())
        });
        self.ended |= ended;
        // A line Ctrl-C settled while the command ran is a history step.
        self.keep_dropped(screen);
        screen.set_status("");
        screen.set_alert(None);
        let command_rows: Vec<Row> = shell_rows(command, Some(false));
        let open = command_opens(command);
        let rows = marked(command_rows, mark("bash", &result));
        screen.insert_opens(
            rows.iter().map(|row| line_of(row)).collect(),
            vec![open; rows.len()],
            ui::Block::Tool,
        );
        // The command's own words: the glyph on the line has already said how
        // it went, so the `exit: N` header would only repeat it.
        if failed("bash", &result) {
            screen.fail(body(&result));
        } else {
            screen.output(body(&result));
        }
        // The output is part of the history now; the fill estimates it on top
        // of the provider's last count, which stays good.
        self.record(json!({
            "role": "user",
            "content": format!("$ {command}\n{result}"),
        }));
        self.show_row(screen);
        screen.repaint();
        // A Shift+Tab typed while the command ran showed at once; the mode is
        // the session's, so it is taken once the command is over.
        if shown.explore != self.mode.explore() {
            self.toggle_explore(&mut Console::Screen { screen, rx });
        }
        queued
    }

    /// `/compact`: ask the model to summarize the session, then continue from
    /// the summary. The body is not rewritten — the summary is appended as a
    /// marked user message and the loader starts replay from it. It is printed
    /// once, under the notice, because it is what the model now carries.
    ///
    /// A line submitted while the request runs comes back like `shell`'s: the
    /// prompt stays live, and nothing typed is lost.
    /// Compaction on axe's own initiative: skipped when the last automatic
    /// attempt failed at this same history and model, until the history has
    /// grown or the model changed — a failure leaves both unchanged, so every
    /// turn would otherwise pay the same summary request again.
    fn auto_compact(&mut self, input: &str, console: &mut Console) -> Option<String> {
        if !self.over_threshold(input) {
            return None;
        }
        let spec = self.spec();
        if let Some((bytes, failed_at)) = &self.compact_failed {
            let grown =
                self.messages.bytes() > bytes.saturating_add(bytes / 4).saturating_add(16_384);
            if *failed_at == spec && !grown {
                return None;
            }
        }
        let before = self.messages.bytes();
        let (queued, cancelled) = self.compact_run(console);
        if !cancelled && self.messages.bytes() == before {
            // Refused, cut or failed: the history stayed as it was. A cancel
            // is the user's choice, not a failure to latch on.
            self.compact_failed = Some((before, spec));
        }
        queued
    }

    /// `/compact`, always tried: a summary the provider cut, returned empty or
    /// refused leaves the history as it was.
    fn compact(&mut self, console: &mut Console) -> Option<String> {
        self.compact_run(console).0
    }

    /// `compact`, and whether the user cancelled it: automatic compaction must
    /// not latch a cancel as a failed request.
    fn compact_run(&mut self, console: &mut Console) -> (Option<String>, bool) {
        if !self.messages.answered() {
            console.output("◦ nothing to compact\n");
            return (None, false);
        }
        // Half the window, as characters (four characters to a token), capped
        // at 200 000; a provider that reports no window gets 60 000, a
        // transcript a 32k model can still take.
        const MOST: usize = 200_000;
        const UNKNOWN: usize = 60_000;
        let budget = match self.context() {
            Some(window) => usize::try_from(window.saturating_mul(2))
                .unwrap_or(MOST)
                .min(MOST),
            None => UNKNOWN,
        };
        // The newest conversation stays verbatim beside the summary, so the
        // model does not have to re-read the files it was just working on.
        let conversation = self.messages.conversation();
        let cut = summary::tail_start(conversation, config::COMPACT_KEEP);
        // A mode note is never in the body, and the new base carries the
        // current one: written after the marker, an old note would outlive the
        // flips that followed it on resume.
        let tail: Vec<Value> = conversation[cut..]
            .iter()
            .filter(|message| !prompt::is_mode_note(message))
            .cloned()
            .collect();
        let prompt = summary::compaction_prompt(&conversation[..cut], budget);
        let request = vec![
            json!({ "role": "system", "content": summary::COMPACT_PROMPT }),
            json!({ "role": "user", "content": prompt }),
        ];
        let cancel = http::Cancel::new();
        let provider = &self.providers[self.provider];
        let model = self.model.clone();
        let level = self.thinking.clone();
        let shape = self.shape.clone();
        let mut queued = None;
        let mut shown = self.shown();
        let mut ended = false;
        let result = match console {
            Console::Screen { screen, rx } => {
                screen.set_status("Compacting");
                screen.repaint();
                let result = thread::scope(|scope| {
                    let handle = scope.spawn(|| {
                        compact_request(
                            provider,
                            &model,
                            shape.as_ref(),
                            level.as_deref(),
                            &request,
                            &cancel,
                        )
                    });
                    let (joined, line) = pump(screen, rx, &cancel, handle, &mut shown, &mut ended);
                    queued = line;
                    joined.unwrap_or_else(|| Err("compaction thread panicked".into()))
                });
                screen.set_status("");
                screen.set_alert(None);
                // A line Ctrl-C settled while the summary was written is a
                // history step, like the one `!cmd` keeps.
                self.keep_dropped(screen);
                result
            }
            Console::Stdout => compact_request(
                provider,
                &model,
                shape.as_ref(),
                level.as_deref(),
                &request,
                &cancel,
            ),
        };

        let mut cancelled = false;
        match result {
            // The user stopped it: closing the socket ends the read early, so
            // the reply comes back cut and that is the cancellation, not the
            // provider's doing.
            Ok(_) | Err(_) if cancel.cancelled() => {
                cancelled = true;
                console.output("× Compaction cancelled\n")
            }
            // A summary the provider cut is only part of the session: the
            // history stays as it was, and the line says why. It is the same
            // test a turn's answer gets.
            Ok(reply) if reply.cut().is_some() => console.error(&format!(
                "compaction: the summary was cut ({}); the session is unchanged",
                reply.cut().unwrap_or_default()
            )),
            Ok(reply) if !reply.text.trim().is_empty() => {
                let summary = reply.text.trim().to_string();
                let replaced = cut as u64;
                let kept = tail.len();
                let content = format!("{COMPACT_NOTE}\n\n{summary}");
                self.messages.restart(
                    self.mode,
                    sandbox_note(),
                    vec![json!({ "role": "user", "content": content })],
                );
                if let Some(store) = self.store.as_mut() {
                    store.compacted(&sessions::compacted(&content, replaced));
                }
                // The tail is written again after the marker: the file has to
                // replay what the live session carries, and the copies before
                // the marker are no longer part of the session.
                for message in tail {
                    self.record(message);
                }
                // The stored count was the old request's; the next reply sets it
                // again, and the estimate stands in until then.
                self.forget_count();
                if let Some(screen) = console.screen() {
                    self.show_row(screen);
                }
                let kept = match kept {
                    0 => String::new(),
                    kept => format!(" ({kept} kept)"),
                };
                console.output(&format!(
                    "◦ compacted {replaced} messages into 1 summary{kept}\n"
                ));
                console.text(&summary);
            }
            Ok(reply) => console.error(&format!(
                "compaction: the model returned nothing ({})",
                summary::no_text(&reply)
            )),
            Err(e) => console.error(&e),
        }
        self.ended |= ended;
        if let Some(screen) = console.screen() {
            screen.repaint();
        }
        // Shift+Tab typed while the summary was being written.
        if shown.explore != self.mode.explore() {
            self.toggle_explore(console);
        }
        (queued, cancelled)
    }

    /// The command and its output as a user message. The `!` is the prompt's
    /// syntax, not the model's, so the message reads as a shell transcript.
    fn run_shell(&mut self, command: &str) -> String {
        let cancel = http::Cancel::new();
        let result = tools::execute(
            "bash",
            &json!({ "command": command }).to_string(),
            &cancel,
            tools::Mode::Normal,
        );
        self.record(json!({
            "role": "user",
            "content": format!("$ {command}\n{result}"),
        }));
        result
    }

    /// Run one turn on its own thread while this one keeps drawing.
    /// `owed`: a `/thoughts` queued behind this request already flipped the
    /// setting the transcript shows, so the turn starts from the flipped one.
    /// `quiet`: a `[bg]` note opened this turn, not a line the user typed.
    fn messages_turn(
        &mut self,
        input: &str,
        owed: bool,
        quiet: bool,
        tx: &Sender<Event>,
        rx: &Receiver<Event>,
        screen: &mut ui::Screen,
    ) -> Result<Vec<String>, String> {
        let started = Instant::now();
        // An earlier turn's reasoning is not part of this one's request: only
        // the turn that streamed it needs it back.
        self.messages.drop_reasoning();
        // pi's trigger: within the reserve of the window, the answer likely has
        // nowhere to go, so the session is summarized before the request rather
        // than after the provider refused or cut it. The user's line is not in the
        // history yet, so it is not part of what gets summarized.
        let mut pending = Vec::new();
        if let Some(line) = self.auto_compact(input, &mut Console::Screen { screen, rx }) {
            pending.push(line);
        }
        self.record(json!({ "role": "user", "content": input }));
        // The first request is the session's name until the model gives it one:
        // show it now, not once the turn is over.
        self.show_row(screen);

        let cancel = http::Cancel::new();
        // A line typed while this turn runs, handed to the turn's own thread so
        // that it joins the history at the next round boundary instead of after
        // the last one. A command cannot go that way and waits for the end.
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let turn_queue = queue.clone();
        // Everything the live prompt owns: the waiting lines, the interrupt,
        // and the unfinished line. The turn's thread owns the history.
        let mut held = TurnState {
            shown: self.shown(),
            thoughts: Arc::new(AtomicBool::new(self.state.thoughts != owed)),
            ..TurnState::default()
        };
        // What the prompt shows, for the turn to read at its next boundary.
        let explore = AtomicBool::new(self.mode.explore());
        let turn_explore = &explore;

        screen.set_status("Waiting for provider");
        screen.repaint();

        // What the last round counted, handed back by the turn's thread. The
        // history is borrowed by that thread, so `self` is out of reach until
        // the scope ends.
        let mut used: Option<turn::Measured> = None;
        let mut live = Live {
            messages: &mut self.messages,
            store: self.store.as_mut(),
        };
        let provider = &self.providers[self.provider];
        let model = self.model.clone();
        let extra = request_body(
            provider,
            self.shape.as_ref(),
            self.thinking.as_deref(),
            true,
        );
        let thoughts = held.thoughts.clone();
        let mode = self.mode;
        let turn_tx = tx.clone();
        let turn_cancel = &cancel;

        let result = thread::scope(|scope| {
            let handle = scope.spawn(move || {
                let mut sink = ChannelSink {
                    tx: turn_tx.clone(),
                    out: TextSink::default(),
                    thoughts,
                    thought: None,
                    showing: false,
                };
                let turn = turn::Turn {
                    ep: &provider.ep,
                    key: provider.key.as_deref(),
                    headers: &provider.headers,
                    model: &model,
                    extra: Some(&extra),
                    mode,
                    explore: Some(turn_explore),
                    queue: Some(&turn_queue),
                    quiet,
                    cancel: turn_cancel,
                };
                let result = turn::run_turn(&turn, &mut live, &mut sink);
                let _ = turn_tx.send(Event::Done(result));
            });

            loop {
                // A signal is acted on here, on the thread that owns the
                // terminal, and not on the signal thread.
                crate::signals::exit_if_requested();
                // Block for the first event, then take everything already
                // queued before drawing once: a repaint per token is a waste.
                let first = match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(ev) => Some(ev),
                    Err(mpsc::RecvTimeoutError::Timeout) => match rx.try_recv() {
                        // The turn may have sent Done just before finishing;
                        // process that event rather than dropping it.
                        Ok(ev) => Some(ev),
                        Err(mpsc::TryRecvError::Empty) if handle.is_finished() => break,
                        Err(mpsc::TryRecvError::Empty) => None,
                        Err(mpsc::TryRecvError::Disconnected) => break,
                    },
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                let Some(first) = first else {
                    // Nothing arrived: the clock still turns the pending row's
                    // spinner, and repaint paints only when it changed.
                    screen.repaint();
                    continue;
                };
                let mut done = false;
                let mut next = Some(first);
                while let Some(ev) = next.take().or_else(|| rx.try_recv().ok()) {
                    // An interrupt does not break the loop: the turn thread
                    // still reports what the killed command did, and `Done`
                    // is the only event that ends the drain.
                    if held.event(ev, screen, &queue, &cancel, &mut used) {
                        done = true;
                        break;
                    }
                }
                explore.store(held.shown.explore, Ordering::Relaxed);
                // One paint per batch: the setters above marked the screen,
                // and a repaint with nothing marked is a no-op.
                screen.repaint();
                if done {
                    break;
                }
            }
            handle.join().is_ok()
        });
        screen.set_status("");
        screen.set_alert(None);
        // The transcript says the turn was stopped: an interrupted reply ends
        // mid-sentence and looks like a finished one otherwise.
        if held.interrupted {
            // No emoji-presentation glyph here: `unicode-width` calls those one
            // cell while the terminal may draw two, and the space after it is
            // the cost.
            screen.error("Turn interrupted — the reply is partial\n");
        }
        // A switch the turn took is in its history already, note and all.
        if let Some(mode) = held.applied {
            self.mode = mode;
        }
        self.ended |= held.ended;
        self.count(used);
        self.show_row(screen);

        // Lines the turn read are submitted lines: the prompt was never the
        // one to commit them, so Up and the next session learn them here.
        let read = std::mem::take(&mut held.read);
        for line in &read {
            self.remember(line, screen);
        }
        // Lines Ctrl-C settled while the turn ran: the screen saw the key and
        // holds them, and only the session can write them down.
        self.keep_dropped(screen);

        // A switch no boundary reached — pressed during the last round —
        // is taken now, so the note sits below the answer and above whatever
        // the user types next.
        if held.shown.explore != self.mode.explore() {
            self.toggle_explore(&mut Console::Screen {
                screen: &mut *screen,
                rx,
            });
        }

        // One small request names the session, once, off the UI thread. The
        // prompt is live immediately; the result is applied at the next poll.
        self.start_naming();
        self.flush_warnings(Some(screen));

        if !result {
            screen.error("axe: turn failed\n");
        }
        if !held.interrupted {
            let failed = held
                .failed
                .as_deref()
                .or((!result).then_some("turn failed"));
            self.ping(started, failed, screen);
        }
        // A request typed while the turn's last round was already in flight
        // never reached a boundary: it is the next turn, like any other line
        // that arrived too late for one, and a command line never entered the
        // queue at all. The REPL runs them in the order they were typed.
        show_queue(screen, &[]);
        pending.extend(held.queued.into_iter().map(|entry| entry.line));
        Ok(pending)
    }

    /// A turn that ran past `"notify.after"` tells a user who looked away
    /// that it is their move: done, or the error that stopped it. The user
    /// stopped an interrupted one themselves, so it never gets here.
    fn ping(&self, started: Instant, failed: Option<&str>, screen: &mut ui::Screen) {
        let Some(notify) = self.notify else {
            return;
        };
        if started.elapsed() < notify.after {
            return;
        }
        // A task still running, or a note the prompt has not read, means the
        // model will answer again on its own: that answer is the user's move,
        // not this one.
        if crate::tools::busy() {
            return;
        }
        let name = self.title().or_else(|| {
            let cwd = std::env::current_dir().ok()?;
            Some(cwd.file_name()?.to_string_lossy().into_owned())
        });
        let outcome = match failed {
            Some(error) => error.lines().next().unwrap_or("failed").to_string(),
            None => "done".to_string(),
        };
        let body = match name {
            Some(name) => format!("{name}: {outcome}"),
            None => outcome,
        };
        let tmux = std::env::var_os("TMUX").is_some_and(|value| !value.is_empty());
        screen.notify(crate::text::notification(notify.via, "axe", &body, tmux));
    }

    /// `quiet`: a `[bg]` note opened the turn, so an empty reply is silence.
    fn turn(
        &mut self,
        sink: &mut dyn Sink,
        cancel: &http::Cancel,
        quiet: bool,
    ) -> Result<(), String> {
        // A piped turn starts the same way: no earlier turn's reasoning rides
        // into this request.
        self.messages.drop_reasoning();
        let provider = &self.providers[self.provider];
        let model = self.model.clone();
        let extra = request_body(
            provider,
            self.shape.as_ref(),
            self.thinking.as_deref(),
            true,
        );
        let turn = turn::Turn {
            ep: &provider.ep,
            key: provider.key.as_deref(),
            headers: &provider.headers,
            model: &model,
            extra: Some(&extra),
            mode: self.mode,
            explore: None,
            queue: None,
            quiet,
            cancel,
        };
        let mut live = Live {
            messages: &mut self.messages,
            store: self.store.as_mut(),
        };
        let ended = turn::run_turn(&turn, &mut live, sink)?;
        // A piped run has no row to show it, but its compaction trigger reads
        // the same count an interactive one does.
        self.count(ended.measured);
        Ok(())
    }

    /// What the last turn measured: the history's size at the round that
    /// reported the count travels with it, so what arrived after it is
    /// estimated on top.
    fn count(&mut self, used: Option<turn::Measured>) {
        self.used = used
            .as_ref()
            .map(|m| m.usage.prompt.saturating_add(m.usage.completion));
        self.cached = used.as_ref().map(|m| m.usage.cached).unwrap_or(0);
        self.cache_write = used.as_ref().map(|m| m.usage.cache_write).unwrap_or(0);
        self.speed = used.as_ref().and_then(|m| m.usage.speed());
        self.used_bytes = used.as_ref().map(|m| m.bytes).unwrap_or(0);
    }

    /// The history or the window changed under the last count: drop it, and
    /// the cache hit that came with it, until the next reply measures again.
    fn forget_count(&mut self) {
        self.count(None);
        self.compact_failed = None;
    }

    /// Slash commands and selection changes. The console is the only thing a
    /// command says anything to, so a terminal and a pipe run the same arms:
    /// the difference is where the text lands, not what it says.
    fn dispatch(&mut self, line: &str, console: &mut Console) -> Cmd {
        match parse_command(line) {
            Command::Empty => Cmd::Continue,
            Command::Exit => Cmd::Exit,
            Command::Help => {
                console.output(&help_text());
                Cmd::Continue
            }
            Command::New => {
                // Read before the reset: the screen is wiped at the boundary, so
                // this line is the only record of what was just saved.
                let saved = self.title().filter(|title| !title.trim().is_empty());
                let was_plain = !self.mode.explore();
                self.new_session(console.screen());
                match saved {
                    Some(title) => console.output(&format!(
                        "◦ New session (saved: {})\n",
                        strip_control(&title)
                    )),
                    None => console.output("◦ New session\n"),
                }
                // A session begins read-only, and `new_session` already wrote
                // that note into its fresh history; the box, the info row and
                // the MCP restart follow the mode the session is in now.
                if was_plain {
                    self.announce_mode(console);
                }
                Cmd::Continue
            }
            Command::Model(spec, scope) => {
                match spec {
                    None => match console {
                        Console::Screen { screen, rx } => self.browse_models(screen, rx, "", scope),
                        Console::Stdout => console.output(&models(&self.providers)),
                    },
                    Some(spec) => match find(&self.providers, &spec) {
                        Some((provider, id)) => self.choose_model(provider, id, scope, console),
                        // On a screen an argument that names no model is a
                        // search, not a mistake: the chooser opens narrowed to
                        // it.
                        None => match console {
                            Console::Screen { screen, rx } => {
                                self.browse_models(screen, rx, &spec, scope)
                            }
                            Console::Stdout => console.error(&format!("unknown model: {spec}")),
                        },
                    },
                }
                Cmd::Continue
            }
            Command::Thinking(rest, scope) => {
                self.ensure_shape(console);
                let input = rest.as_deref().unwrap_or("").trim().to_string();
                if input.is_empty() {
                    let level = match scope {
                        Scope::Dir => self.thinking.clone(),
                        Scope::Global => {
                            let spec = self.spec();
                            let defaults = self.defaults();
                            let saved = defaults.thinking_for(&spec);
                            settle_level(
                                &self.providers[self.provider].cfg,
                                self.shape.as_ref(),
                                saved,
                            )
                        }
                    };
                    self.report_thinking(scope, level.as_deref(), console);
                    return Cmd::Continue;
                }
                match set_thinking(
                    &self.providers[self.provider].cfg,
                    self.shape.as_ref(),
                    &input,
                ) {
                    Ok(level) => self.choose_level(level, scope, console),
                    Err(e) => console.error(&e),
                }
                Cmd::Continue
            }
            Command::Thoughts => {
                self.state.thoughts = !self.state.thoughts;
                if let Err(e) = self.save_state() {
                    self.warn(format!("state: {e}"));
                }
                console.output(&format!(
                    "Thoughts: {}\n",
                    if self.state.thoughts { "on" } else { "off" }
                ));
                Cmd::Continue
            }
            Command::Explore(want) => {
                // `on`/`off` name a side; a session already on it is left as
                // it is. Bare `/explore` toggles.
                if want.is_none_or(|on| on != self.mode.explore()) {
                    self.toggle_explore(console);
                }
                Cmd::Continue
            }
            Command::Mcp(rest) => {
                // A load is a handshake that can take seconds: the row says so.
                let loading = rest.split_whitespace().next() == Some("load");
                if let (true, Some(screen)) = (loading, console.screen()) {
                    screen.set_status("Loading MCP server");
                    screen.repaint();
                }
                let out = mcp::dispatch(&rest);
                if let (true, Some(screen)) = (loading, console.screen()) {
                    screen.set_status("");
                }
                console.output(&out);
                Cmd::Continue
            }
            Command::Sessions(query) => {
                self.sessions(query.as_deref().unwrap_or(""), console);
                Cmd::Continue
            }
            Command::Provider => {
                match console {
                    Console::Screen { screen, rx } => {
                        let in_use = self.providers[self.provider].name.clone();
                        if let Some(change) = startup::manage(screen, rx, &self.sid, &in_use) {
                            self.apply_provider(change);
                        }
                        // A line Ctrl-C settled while a provider was checked is
                        // a history step, like the ones `!cmd` keeps.
                        self.keep_dropped(screen);
                    }
                    Console::Stdout => console.error("/provider needs a terminal"),
                }
                Cmd::Continue
            }
            Command::Compact(Some(at)) => {
                match self.set_compact_at((at > 0).then_some(at)) {
                    Ok(()) => console.output(&match at {
                        0 => "◦ compaction threshold cleared\n".to_string(),
                        at => format!("◦ compaction at {at} tokens\n"),
                    }),
                    Err(e) => console.error(&e),
                }
                Cmd::Continue
            }
            Command::Compact(None) => Cmd::Compact,
            Command::Skills => {
                console.output(&self.skill_listing());
                Cmd::Continue
            }
            Command::Skill(name, request) => {
                match self.skills.iter().find(|skill| skill.name == name) {
                    Some(skill) => match skills::invocation(skill, &request) {
                        Ok(text) => Cmd::Turn(text),
                        Err(e) => {
                            console.error(&e);
                            Cmd::Continue
                        }
                    },
                    None => {
                        // A skill is read at startup, so one written this
                        // session is not in the list yet: say so where it is hit.
                        console.error(&format!(
                            "unknown skill: {name} (/skills lists what loaded; a new skill needs a restart)"
                        ));
                        Cmd::Continue
                    }
                }
            }
            Command::Unknown(input) => {
                console.error(&format!("unknown command: {input}"));
                Cmd::Continue
            }
            Command::Shell(command) => Cmd::Shell(command),
            Command::Turn(input) => {
                self.ensure_shape(console);
                Cmd::Turn(input)
            }
        }
    }

    /// `/sessions`: the chooser when there is a screen, a numbered list when
    /// there is not.
    fn sessions(&mut self, query: &str, console: &mut Console) {
        match console {
            Console::Screen { screen, rx } => self.browse_sessions(screen, rx, query),
            Console::Stdout => self.list_piped(query),
        }
    }
}

// ---- the live prompt ----

/// What the live prompt owns while a turn runs: the lines waiting for a
/// boundary, the interrupt's two-press arming, and the text that is not a
/// finished line yet. The turn's thread owns the history; this owns what a key
/// or an event does to the frame.
#[derive(Default)]
struct TurnState {
    /// Submitted lines, oldest first.
    queued: Vec<Pending>,
    /// Lines Up took back after the turn had read them: their echo is still
    /// owed, and it must not take a waiting line off the frame with it.
    awaiting: usize,
    /// Streamed text up to the last newline is permanent; the rest is the line
    /// still being written.
    partial: String,
    /// Reasoning before the answer. Its last line is unfinished until the
    /// answer starts or the round ends, so it is held until then.
    thought: String,
    /// The mode the prompt shows. Shift+Tab flips it at once; the turn takes
    /// it at its next round boundary.
    shown: Shown,
    /// The mode the turn last took, its note already in the history.
    applied: Option<tools::Mode>,
    /// Whether reasoning is shown. `/thoughts` flips it at once, for the
    /// sink's next chunk; the line itself still waits for the turn's end,
    /// where its notice and the saved state catch up.
    thoughts: Arc<AtomicBool>,
    /// ESC asks first: one press offers the interrupt, the next takes it.
    armed: bool,
    /// Whether the turn was actually stopped, for the line that says so.
    interrupted: bool,
    /// Ctrl-D (or the end of input) met the turn: the work stops and the
    /// session ends rather than returning to the prompt.
    ended: bool,
    /// The error that ended the turn, for the notification that reports it.
    failed: Option<String>,
    /// Lines the turn took into its history. The prompt was not there to commit
    /// them — a queued line is taken, not committed — so their memory is owed
    /// when the turn is over.
    read: Vec<String>,
}

impl TurnState {
    /// One event from a producer. Returns whether the turn is over.
    fn event(
        &mut self,
        event: Event,
        screen: &mut ui::Screen,
        queue: &Queue,
        cancel: &http::Cancel,
        used: &mut Option<turn::Measured>,
    ) -> bool {
        match event {
            Event::Key(key) => return self.key(key, screen, queue, cancel),
            Event::Paste(text) => screen.insert_text(&text),
            Event::Mouse(mouse) => screen.mouse(mouse),
            // The turn took a queued line into its history: it is no longer
            // pending, and it belongs in the transcript at the point the model
            // saw it. The queue is read oldest first, which is the row the
            // frame drops.
            Event::User(line) => self.took(&line, screen),
            // The turn took a switch at a boundary: the line says so where
            // the model read the note.
            Event::Mode(mode, notices) => {
                self.applied = Some(mode);
                screen.set_status("");
                screen.output(mode_line(mode));
                for line in notices {
                    screen.output(&format!("{line}\n"));
                }
            }
            // Model text, already spaced by the sink.
            Event::Printed(text) => self.printed(&text, screen),
            // A tool call and its outcome on its first row.
            Event::Echo {
                rows,
                opens,
                error,
                full,
            } => {
                // A round that only reasoned and called a tool: its thought
                // ends here, before the call it produced.
                let tail = std::mem::take(&mut self.thought);
                screen.thought(&tail);
                // The command that was running is in the transcript now; the
                // pending row goes back to being empty.
                screen.set_status("");
                screen.insert_opens(
                    rows.iter().map(|row| line_of(row)).collect(),
                    opens,
                    ui::Block::Tool,
                );
                if let Some(error) = &error {
                    screen.fail_open(error, full);
                }
            }
            // Reasoning, dim: it precedes the answer and is not the answer, and
            // it must not disturb the pending row.
            Event::Thought(text) => self.reasoned(&text, screen),
            Event::Status(text) => {
                if screen.status() != text {
                    screen.set_status(&text);
                }
            }
            // The round is not a whole answer: the line says what cut it, and
            // the pending row belongs to the next round.
            Event::Cut(why) => {
                screen.set_status("");
                screen.error(&format!("axe: {why}\n"));
            }
            // The area under us changed: paint even if no state did.
            Event::Resize => screen.invalidate(),
            Event::Done(Err(e)) => {
                screen.error(&format!("axe: {e}\n"));
                self.failed = Some(e);
                return true;
            }
            Event::Done(Ok(ended)) => {
                *used = ended.measured;
                // A cancel behind a turn that had already finished is no
                // interrupt: the whole answer is on screen.
                if !ended.stopped {
                    self.interrupted = false;
                }
                let tail = std::mem::take(&mut self.thought);
                screen.thought(&tail);
                // The last block has no ending line of its own.
                screen.flush();
                self.partial.clear();
                return true;
            }
            Event::Eof => {
                // The input is over: the turn stops, and so does the session
                // once it has. The drain keeps going — the turn still owes its
                // `User` and `Done` events, and a line it already took into the
                // history must never go back to the REPL as unsent.
                self.interrupted = true;
                self.ended = true;
                cancel.cancel();
            }
        }
        false
    }

    /// A key reached the live prompt. ESC is the interrupt and takes two
    /// presses: the first offers it and any other key withdraws the offer, so
    /// a mistyped ESC cannot end a turn that was nearly done. The flag ends the
    /// turn between requests; the socket shutdown unblocks the one in flight.
    fn key(
        &mut self,
        key: KeyEvent,
        screen: &mut ui::Screen,
        queue: &Queue,
        cancel: &http::Cancel,
    ) -> bool {
        if key.code == KeyCode::Esc && !screen.detail_open() {
            if self.armed {
                self.interrupted = true;
                cancel.cancel();
                screen.set_alert(Some("× Interrupting"));
            } else {
                self.armed = true;
                screen.set_alert(Some("× press ESC again to interrupt"));
            }
            return false;
        }
        if self.armed {
            self.armed = false;
            screen.set_alert(None);
        }
        match screen.apply_key(key) {
            ui::Action::Eof => {
                // Ctrl-D ends input everywhere: it stops the turn it meets and
                // the session ends when the turn has.
                self.interrupted = true;
                self.ended = true;
                cancel.cancel();
            }
            ui::Action::Submit => self.submit(screen, queue),
            // Up: the waiting lines come back to the prompt, above what was
            // typed, and the frame lets go of them.
            ui::Action::Recall => self.recall(screen, queue),
            // The prompt shows it now; the round in flight keeps its mode,
            // and the turn takes the new one at the next boundary.
            ui::Action::Explore => self.shown.flip(screen),
            // A chooser only exists while idle. Alt+Q asks the host, which the
            // turn owns nothing of, so a selection still lands in the prompt.
            ui::Action::Quote => clip::quote(screen),
            ui::Action::MenuStep(_)
            | ui::Action::MenuAccept
            | ui::Action::MenuCancel
            | ui::Action::MenuDelete => {}
            // Ctrl-C during a turn settles the line as a history step too: the
            // screen holds it, and the session writes it when the turn ends.
            ui::Action::Dropped => {}
            ui::Action::None => {}
        }
        false
    }

    /// A submitted line. Queued without echoing here: the transcript shows the
    /// line where the model saw it, which is the round boundary the turn takes
    /// it at, or the turn's end for a command. A plain request reaches the
    /// model between rounds; a command needs the session and the screen, so it
    /// waits for the REPL loop.
    fn submit(&mut self, screen: &mut ui::Screen, queue: &Queue) {
        if screen.is_empty() {
            return;
        }
        let line = screen.take();
        // A line of nothing but spaces is no message at all: it leaves no
        // queue row and no `█` block when the turn would have read it.
        if line.trim().is_empty() {
            return;
        }
        let turn = match parse_command(&line) {
            Command::Turn(input) => {
                queue
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push_back(input);
                true
            }
            Command::Thoughts => {
                self.thoughts.fetch_xor(true, Ordering::Relaxed);
                false
            }
            _ => false,
        };
        self.queued.push(Pending { line, turn });
        show_queue(screen, &self.queued);
    }

    fn recall(&mut self, screen: &mut ui::Screen, queue: &Queue) {
        // A `/thoughts` taken back is not typed after all: its flip is undone.
        for entry in &self.queued {
            if !entry.turn && matches!(parse_command(&entry.line), Command::Thoughts) {
                self.thoughts.fetch_xor(true, Ordering::Relaxed);
            }
        }
        let (kept, read) = take_back(queue, &self.queued);
        self.awaiting += read;
        self.queued.clear();
        show_queue(screen, &self.queued);
        recall_lines(screen, &kept);
    }

    /// The turn read the oldest line still on the frame. One Up took back was
    /// read too, so only its echo is due.
    fn took(&mut self, line: &str, screen: &mut ui::Screen) {
        if self.awaiting > 0 {
            self.awaiting -= 1;
        } else if let Some(at) = self.queued.iter().position(|entry| entry.turn) {
            self.queued.remove(at);
            show_queue(screen, &self.queued);
        }
        self.read.push(line.to_string());
        screen.echo_user(line);
    }

    /// Model text: everything up to the last newline is a finished line.
    fn printed(&mut self, text: &str, screen: &mut ui::Screen) {
        // The answer starting is the end of the thought: its unfinished last
        // line goes out first.
        let tail = std::mem::take(&mut self.thought);
        screen.thought(&tail);
        self.partial.push_str(text);
        // Lines end at a newline; blank lines at the tail are the separator
        // before whatever comes next, so they wait. A chunk boundary cannot
        // then split one paragraph break into two.
        let tail = self.partial.len() - self.partial.trim_end_matches('\n').len();
        if tail > 0 {
            let end = self.partial.len() - (tail - 1);
            let finished: String = self.partial.drain(..end).collect();
            if !finished.is_empty() {
                screen.text(&finished);
            }
        }
        // The unfinished line is not the status: the row says what the turn is
        // doing, not what it says.
        screen.set_status("Responding");
    }

    fn reasoned(&mut self, text: &str, screen: &mut ui::Screen) {
        self.thought.push_str(text);
        let finished = match self.thought.rfind('\n') {
            Some(at) => self.thought.drain(..=at).collect::<String>(),
            None => String::new(),
        };
        screen.thought(&finished);
    }
}

// ---- output ----

/// Where a command's output goes. The screen writes it into the transcript;
/// without a terminal, stdout gets the same text. Only a chooser needs the
/// screen itself, so the console hands it out and the other arms never ask.
enum Console<'a> {
    Screen {
        screen: &'a mut ui::Screen,
        rx: &'a Receiver<Event>,
    },
    Stdout,
}

impl Console<'_> {
    fn output(&mut self, text: &str) {
        match self {
            Console::Screen { screen, .. } => screen.output(text),
            Console::Stdout => {
                crate::text::out(&terminal_text(text));
                if !text.ends_with('\n') {
                    crate::text::out("\n");
                }
            }
        }
    }

    /// The model's words when no turn is around them: `/compact`'s summary is
    /// markdown like an answer, written as its own block; a pipe renders it the
    /// same way it renders a turn's text.
    fn text(&mut self, text: &str) {
        match self {
            Console::Screen { screen, .. } => {
                screen.text(text);
                screen.flush();
            }
            Console::Stdout => {
                for line in markdown::document(text, 0) {
                    crate::text::out(&format!("{}\n", markdown::ansi(&line)));
                }
            }
        }
    }

    /// A failure, with the `axe:` the user reads and the model never sees.
    fn error(&mut self, text: &str) {
        let text = strip_control(text);
        match self {
            Console::Screen { screen, .. } => screen.error(&format!("axe: {text}\n")),
            Console::Stdout => crate::text::warn(&text),
        }
    }

    fn screen(&mut self) -> Option<&mut ui::Screen> {
        match self {
            Console::Screen { screen, .. } => Some(screen),
            Console::Stdout => None,
        }
    }

    /// The selection row: a screen has one, a pipe does not.
    fn info(&mut self, parts: Vec<(ui::Info, String)>) {
        if let Some(screen) = self.screen() {
            screen.set_info(parts);
        }
    }

    /// The prompt's box, which changes color with the tool set.
    fn explore(&mut self, on: bool) {
        if let Some(screen) = self.screen() {
            screen.set_explore(on);
        }
    }
}

/// The transcript's line for a mode the session has taken.
fn mode_line(mode: tools::Mode) -> &'static str {
    if mode.explore() {
        "Explore: on — the model can read, run commands and search the web, \
         but not change your files\n"
    } else {
        "Explore: off — the model can change your files; web search and fetch \
         are off\n"
    }
}

// ---- the sinks ----

struct ChannelSink {
    tx: Sender<Event>,
    out: TextSink,
    /// Reasoning is shown in the transcript unless `/thoughts` turned it off.
    /// Read on every chunk, so a flip mid-turn takes the next one.
    thoughts: Arc<AtomicBool>,
    /// When the hidden reasoning of this round began, for the one line that
    /// replaces it in the transcript.
    thought: Option<Instant>,
    /// Whether this round's reasoning reached the transcript, so a flip to
    /// hidden ends the paragraph it left open.
    showing: bool,
}

impl ChannelSink {
    fn send(&self, event: Event) {
        let _ = self.tx.send(event);
    }

    /// Hidden reasoning ends at the first thing that follows it: the answer,
    /// a tool call, or the round itself. What reaches the transcript then is
    /// its duration, on one line, where the thought would have been.
    fn end_thought(&mut self) {
        self.showing = false;
        if let Some(start) = self.thought.take() {
            self.send(Event::Thought(format!(
                "Thought ({:.1}s)\n",
                start.elapsed().as_secs_f32()
            )));
        }
    }
}

impl Sink for ChannelSink {
    fn text(&mut self, text: &str) {
        // Some providers send `content: ""` on every delta, reasoning ones
        // included. Empty text is not the answer starting, so it must not end
        // the thought: that would put one "Thought (0.0s)" line per chunk.
        if text.is_empty() {
            return;
        }
        self.end_thought();
        let mut done = String::new();
        self.out.push(text, &mut done);
        if !done.is_empty() {
            self.send(Event::Printed(done));
        }
    }

    fn status(&mut self, text: &str) {
        self.send(Event::Status(text.to_string()));
    }

    fn echo(&mut self, echo: &turn::Echo) {
        self.end_thought();
        let rows = marked(echo.rows.to_vec(), echo.mark);
        self.send(Event::Echo {
            rows,
            opens: echo.opens.rows.clone(),
            error: echo.error.map(str::to_string),
            full: echo.opens.error.clone(),
        });
    }

    fn cut(&mut self, why: &str) {
        self.end_thought();
        self.send(Event::Cut(why.to_string()));
    }

    fn end_round(&mut self) {
        self.end_thought();
        self.out.commit();
        if self.out.take_wrote() {
            // The reply ended without a final newline, so the line it left
            // unfinished becomes permanent here.
            self.send(Event::Printed("\n".to_string()));
        }
    }

    fn user(&mut self, line: &str) {
        self.end_thought();
        // The block above is finished: the blank line between the two is the
        // writer's, not this sink's.
        self.out.commit();
        self.send(Event::User(line.to_string()));
    }

    fn mode(&mut self, mode: tools::Mode, notices: &[String]) {
        self.end_thought();
        self.out.commit();
        self.send(Event::Mode(mode, notices.to_vec()));
    }

    fn reasoning(&mut self, text: &str) {
        // The model working, shown or not: the row says so either way. The
        // turn loop drops a repeat, so one per delta costs nothing extra.
        self.send(Event::Status("Thinking".to_string()));
        if self.thoughts.load(Ordering::Relaxed) {
            // Shown from here on: what was hidden so far is its duration, a
            // paragraph of its own above the text that follows.
            if self.thought.is_some() {
                self.end_thought();
                self.send(Event::Thought("\n".to_string()));
            }
            self.showing = true;
            self.send(Event::Thought(text.to_string()));
        } else {
            // Hidden from here on: the shown part's open line and paragraph
            // end, so the duration line cannot run into it.
            if std::mem::take(&mut self.showing) {
                self.send(Event::Thought("\n\n".to_string()));
            }
            // The thought is hidden, but not its cost: its first chunk starts
            // the clock, and `end_thought` puts the duration in its place.
            self.thought.get_or_insert_with(Instant::now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::{call_line, plain_text, shell_line, Paint};

    use ratatui::crossterm::event::KeyModifiers;

    use crate::text::oneline;

    /// The info row as one line: the screen joins the pieces, and so does
    /// anything that asserts on them.
    fn info_text(session: &Session) -> String {
        ui::info_text(&session.info())
    }

    #[test]
    fn control_bytes_are_stripped_but_lines_survive() {
        assert_eq!(strip_control("a\x1b[31mb\nc\td\u{9b}"), "a[31mb\nc\td");
    }

    #[test]
    fn parses_commands_once() {
        assert_eq!(parse_command("  "), Command::Empty);
        assert_eq!(parse_command("/model"), Command::Model(None, Scope::Dir));
        assert_eq!(
            parse_command("/model a/b"),
            Command::Model(Some("a/b".into()), Scope::Dir)
        );
        // `-g`/`--global` is a flag as a whole word; a spec that merely starts
        // with it is still a spec, and a search still narrows the chooser.
        assert_eq!(
            parse_command("/model -g"),
            Command::Model(None, Scope::Global)
        );
        assert_eq!(
            parse_command("/model --global a/b"),
            Command::Model(Some("a/b".into()), Scope::Global)
        );
        assert_eq!(
            parse_command("/model -g  open/code"),
            Command::Model(Some("open/code".into()), Scope::Global)
        );
        assert_eq!(
            parse_command("/model -gpt"),
            Command::Model(Some("-gpt".into()), Scope::Dir)
        );
        assert_eq!(
            parse_command("/thinking"),
            Command::Thinking(None, Scope::Dir)
        );
        assert_eq!(
            parse_command("/thinking high"),
            Command::Thinking(Some("high".into()), Scope::Dir)
        );
        assert_eq!(
            parse_command("/thinking -g high"),
            Command::Thinking(Some("high".into()), Scope::Global)
        );
        assert_eq!(
            parse_command("/thinking --global"),
            Command::Thinking(None, Scope::Global)
        );
        assert_eq!(
            parse_command("/sessions q"),
            Command::Sessions(Some("q".into()))
        );
        assert_eq!(parse_command("/compact"), Command::Compact(None));
        assert_eq!(
            parse_command("/compact --at 300000"),
            Command::Compact(Some(300000))
        );
        assert_eq!(parse_command("/compact --at 0"), Command::Compact(Some(0)));
        assert!(matches!(
            parse_command("/compact --at nope"),
            Command::Unknown(_)
        ));
        assert!(slash::COMMANDS.contains(&"/compact"));
        assert_eq!(parse_command("! ls"), Command::Shell("ls".into()));
        assert_eq!(parse_command("!"), Command::Empty);
        assert_eq!(parse_command("hello"), Command::Turn("hello".into()));
        // The message is the line as typed: the command table matches the
        // trimmed form, the model gets the indent and the tail.
        assert_eq!(
            parse_command("    fn main() {"),
            Command::Turn("    fn main() {".into())
        );
        assert_eq!(parse_command(" hello  "), Command::Turn(" hello  ".into()));
        assert_eq!(parse_command("  /help"), Command::Help);
        assert_eq!(parse_command("/skills"), Command::Skills);
        assert_eq!(
            parse_command("/skill:pdf-tools extract it"),
            Command::Skill("pdf-tools".into(), "extract it".into())
        );
        assert_eq!(
            parse_command("/skill:pdf-tools"),
            Command::Skill("pdf-tools".into(), String::new())
        );
        assert_eq!(parse_command("/skill:"), Command::Unknown("/skill:".into()));
        assert_eq!(parse_command("/modelx"), Command::Unknown("/modelx".into()));
        // The listing lives on `/model` now; the old spelling is not an alias.
        assert_eq!(parse_command("/models"), Command::Unknown("/models".into()));
    }

    /// pi's keep-recent: the newest conversation stays verbatim beside the
    /// summary, so the round after a compaction does not re-read what the model
    /// just knew — and a kept tool result never loses the call it answers.
    #[test]
    fn a_compaction_keeps_the_newest_messages_verbatim() {
        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"the summary"}}]}"#,
            "[DONE]",
        ])]);
        let mut session = session_at(&server);
        for at in 0..4 {
            session.record(json!({ "role": "user", "content": format!("question {at}") }));
            session.record(json!({ "role": "assistant", "content": "x".repeat(40_000) }));
        }
        let mut console = Console::Stdout;
        assert!(session.compact(&mut console).is_none());
        let kept: Vec<String> = session.messages.conversation()[1..]
            .iter()
            .filter_map(|message| message["content"].as_str())
            .map(str::to_string)
            .collect();
        assert!(
            kept.iter().any(|text| text.starts_with("xxxx")),
            "{} kept",
            kept.len()
        );
        assert!(!kept.iter().any(|text| text == "question 0"), "{kept:?}");
        for (at, message) in session.messages.conversation()[1..].iter().enumerate() {
            if message["role"].as_str() == Some("tool") {
                assert_eq!(
                    session.messages.conversation()[at]["role"].as_str(),
                    Some("assistant"),
                    "{kept:?}"
                );
            }
        }
    }

    /// A compaction with a tail is append-only: the marker goes into the body,
    /// the kept messages follow it, and a resume replays exactly what the live
    /// session carried.
    #[test]
    fn a_compaction_with_a_tail_resumes_from_the_marker_and_the_tail() {
        let dir = crate::state::testenv::dir("main-compact-resume");
        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"the summary"}}]}"#,
            "[DONE]",
        ])]);
        let mut session = session_at(&server);
        session.store = Some(Store::fresh(dir.clone(), "abc123"));
        for at in 0..4 {
            session.record(json!({ "role": "user", "content": format!("question {at}") }));
            session.record(json!({ "role": "assistant", "content": "x".repeat(40_000) }));
        }
        let mut console = Console::Stdout;
        assert!(session.compact(&mut console).is_none());
        let live = session.messages.all().to_vec();
        assert!(live.len() > 3, "a tail was kept: {}", live.len());

        let mut meta = sessions::Meta::load(&dir, "abc123").unwrap();
        let mut warnings = Vec::new();
        let replayed = sessions::load_messages(&dir, &mut meta, &mut warnings).unwrap();
        assert_eq!(replayed.len(), live.len() - 2, "the marker and its tail");
        assert_eq!(replayed[0], live[2], "the summary is the marker");
        assert_eq!(replayed[1], live[3], "then the tail, in order");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A kill between a call's record and its result's leaves a body that every
    /// provider refuses; the resumed session sends a request that answers the
    /// call instead, so the break costs the call and not the session.
    #[test]
    fn a_body_a_kill_broke_resumes_into_a_request_the_provider_takes() {
        let _guard = crate::tools::TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let dir = crate::state::testenv::dir("main-resume-unanswered");
        let meta = sessions::Meta::new("abc123");
        meta.save(&dir).unwrap();
        let mut log = sessions::Log::open(&dir, "abc123").unwrap();
        log.append(&json!({ "role": "user", "content": "read both" }))
            .unwrap();
        log.append(&json!({ "role": "assistant", "content": "", "tool_calls": [
            { "id": "a", "type": "function", "function": { "name": "read", "arguments": "{}" } },
            { "id": "b", "type": "function", "function": { "name": "read", "arguments": "{}" } },
        ]}))
        .unwrap();
        log.append(&json!({ "role": "tool", "tool_call_id": "a", "content": "one" }))
            .unwrap();
        drop(log);

        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"ok"}}]}"#,
            "[DONE]",
        ])]);
        let mut session = session_at(&server);
        // Wide enough that the round is the only request: this tests replay,
        // not the compaction trigger.
        session.providers[0].models[0].context = Some(200_000);
        session.store = Some(Store::fresh(dir.clone(), "abc123"));
        let (tx, rx) = events();
        let mut screen = ui::Screen::test_screen(60, 20);
        session.resume("abc123", Some(&mut screen)).unwrap();
        assert!(
            screen
                .transcript()
                .iter()
                .any(|row| row.contains("repaired")),
            "the repair is named: {:?}",
            screen.transcript()
        );

        session
            .messages_turn("go on", false, false, &tx, &rx, &mut screen)
            .unwrap();
        let roles: Vec<&str> = session
            .messages
            .conversation()
            .iter()
            .map(|message| message["role"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(
            roles,
            vec!["user", "assistant", "tool", "tool", "user", "assistant"]
        );
        assert_eq!(session.messages.conversation()[3]["tool_call_id"], "b");
        // The request itself carries the answer before the round that asked
        // for it: a provider reads the gap, not the transcript.
        let request = body_of(&server.text());
        let answered = request.find(r#""tool_call_id":"b""#).expect("the answer");
        let asked = request.find("go on").expect("the next request");
        assert!(answered < asked, "{request}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// INTERNAL.md ships through `about`, so it is the contract the model reads;
    /// `/help` is the same list for the session. A command, a config key or a
    /// tool missing from either is a stale contract, not a doc nit — and the two
    /// reviews before this one found exactly that drift with nothing failing.
    #[test]
    fn the_contract_lists_every_command_key_and_tool() {
        let manual = include_str!("../INTERNAL.md");
        let help = help_text();
        // Read under the environment lock: a test that moves HOME could change
        // the path between `help_text` and this line.
        crate::state::testenv::with_env_lock(|| {
            assert!(help_text().contains(&*config::path().unwrap().to_string_lossy()));
        });
        for name in slash::COMMANDS {
            assert!(HELP.contains(name), "{name} is missing from HELP");
            assert!(manual.contains(name), "{name} is missing from the manual");
        }
        assert!(help.contains("mcp.json"), "{help}");
        for key in config::TOP_KEYS.iter().chain(config::PROVIDER_KEYS) {
            assert!(manual.contains(key), "{key} is missing from the manual");
        }
        // The nine are the manual's tools table: `read(path, …)` and so on.
        for tool in tools::definitions().as_array().expect("the array") {
            let name = tool["function"]["name"].as_str().expect("a name");
            if name.starts_with("mcp__") {
                continue;
            }
            assert!(
                manual.contains(&format!("`{name}(")),
                "{name} is missing from the manual"
            );
        }
    }

    /// A flip is history, not prefix: the request's system prompt and tools are
    /// the same bytes before and after it, which is what keeps the provider's
    /// cache warm — and what makes the refusal, not the catalogue, the mode's
    /// job.
    #[test]
    fn a_mode_flip_appends_a_note_and_changes_nothing_above_it() {
        let server = Server::new(vec![
            sse(&[r#"{"choices":[{"delta":{"content":"one"}}]}"#, "[DONE]"]),
            sse(&[r#"{"choices":[{"delta":{"content":"two"}}]}"#, "[DONE]"]),
        ]);
        let mut session = session_at(&server);
        session.record(json!({ "role": "user", "content": "hi" }));
        session
            .turn(&mut PlainSink::default(), &http::Cancel::new(), false)
            .unwrap();
        let first = body_of(&server.text());
        session.set_mode(tools::Mode::Normal);
        session.record(json!({ "role": "user", "content": "again" }));
        session
            .turn(&mut PlainSink::default(), &http::Cancel::new(), false)
            .unwrap();
        let second = body_of(&server.text());

        let first: Value = serde_json::from_str(&first).expect("a request body");
        let second: Value = serde_json::from_str(&second).expect("a request body");
        assert_eq!(
            first["tools"], second["tools"],
            "the catalogue is unchanged"
        );
        assert_eq!(
            first["messages"][0], second["messages"][0],
            "the system prompt is unchanged"
        );
        // The flip is in the history, after the prefix.
        let notes: Vec<&str> = second["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .filter_map(|message| message["content"].as_str())
            .filter(|text| text.starts_with("explore mode:"))
            .collect();
        assert!(notes.len() >= 2, "{notes:?}");
        assert!(notes.last().unwrap().starts_with("explore mode: off"));
    }

    #[test]
    fn the_cli_answers_before_it_runs() {
        let args = |line: &str| {
            line.split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            cli(args("").into_iter()),
            Cli::Run(Options::default()),
            "no flag is a plain session"
        );
        for flag in ["--unsafe", "-u"] {
            assert_eq!(
                cli(args(flag).into_iter()),
                Cli::Run(Options {
                    unsafe_mode: true,
                    ..Options::default()
                }),
                "{flag}"
            );
            assert_eq!(
                cli(args(flag).into_iter()).start(),
                Some(tools::Mode::Normal),
                "{flag}"
            );
        }
        assert_eq!(
            cli(args("--explore").into_iter()).start(),
            Some(tools::Mode::Explore)
        );
        // `--prompt` takes the next argument whole, as a message rather than
        // a line to parse.
        assert_eq!(
            cli(vec!["--prompt".to_string(), "do it now".to_string()].into_iter()),
            Cli::Run(Options {
                prompt: Some("do it now".into()),
                ..Options::default()
            })
        );
        // What an `agent` call hands its child: a directory, a model, a
        // thinking level, a session that leaves no file, and no recursion.
        assert_eq!(
            cli(args("-C sub -m m/m --thinking high --no-session --subagents false").into_iter()),
            Cli::Run(Options {
                dir: Some("sub".into()),
                model: Some("m/m".into()),
                thinking: Some("high".into()),
                no_session: true,
                subagents: Some(false),
                ..Options::default()
            })
        );
        // A flag that wants a value and has none is an argument axe does not
        // take, not a session that silently ran without it.
        for arg in ["-C", "-m", "--thinking", "--subagents"] {
            assert_eq!(
                cli(args(arg).into_iter()),
                Cli::Unknown(arg.to_string()),
                "{arg}"
            );
        }
        // The flag is the start's mode and nothing else: a config that asks
        // for read-only is overridden by it, and nothing else names a mode.
        assert_eq!(cli(args("").into_iter()).start(), None);
        for flag in ["--version", "-V"] {
            assert_eq!(cli(args(flag).into_iter()), Cli::Version, "{flag}");
        }
        for flag in ["--help", "-h"] {
            assert_eq!(cli(args(flag).into_iter()), Cli::Help, "{flag}");
        }
        assert_eq!(cli(args("upgrade").into_iter()), Cli::Upgrade);
        assert_eq!(
            cli(args("--explore upgrade").into_iter()),
            Cli::Unknown("upgrade".to_string())
        );
        assert_eq!(
            cli(args("upgrade --nope").into_iter()),
            Cli::Unknown("--nope".to_string())
        );
        assert_eq!(
            cli(args("--subagents perhaps").into_iter()),
            Cli::BadValue("--subagents".into(), "perhaps".into()),
            "the value, not the flag, is what axe cannot take"
        );
        assert_eq!(
            cli(args("--subagents true upgrade").into_iter()),
            Cli::Unknown("upgrade".into()),
            "an explicit default is still a flag before upgrade"
        );
        // Anything else is named, not ignored: a flag that does nothing reads
        // as a setting that did nothing.
        for arg in ["--nope", "notes.txt"] {
            assert_eq!(
                cli(args(arg).into_iter()),
                Cli::Unknown(arg.to_string()),
                "{arg}"
            );
        }
        let text = usage();
        for needle in [
            "--version",
            "--help",
            "--unsafe",
            "-u",
            "--explore",
            "-C DIR",
            "-m MODEL",
            "--thinking",
            "--no-session",
            "--subagents",
            "< prompts",
            "commands:",
            "upgrade",
        ] {
            assert!(text.contains(needle), "{needle} missing from usage");
        }
        crate::state::testenv::with_env_lock(|| {
            assert!(usage().contains(&*config::path().unwrap().to_string_lossy()));
        });
    }

    #[test]
    fn a_help_test_mentions_the_mcp_subcommands() {
        for verb in [
            "/mcp add",
            "/mcp remove",
            "/mcp forget",
            "/mcp list",
            "/mcp help",
        ] {
            assert!(HELP.contains(verb), "{verb} missing from HELP");
        }
    }

    #[test]
    fn help_names_the_keys_and_a_new_directory_is_told_where_to_start() {
        // The prompt is the only place a user learns these without the manual.
        for needle in ["Tab", "Ctrl+R", "Shift+Tab", "keys"] {
            assert!(HELP.contains(needle), "{needle} missing from HELP");
        }
        let explore = startup::first_run_note(tools::Mode::Explore);
        assert!(explore.contains("/explore"), "{explore}");
        for note in [explore, startup::first_run_note(tools::Mode::Normal)] {
            assert!(note.contains("/help") && note.contains("Tab"), "{note}");
        }
        // Normal mode has no write tool to explain, so the note must not name
        // the toggle that would turn one on.
        assert!(!startup::first_run_note(tools::Mode::Normal).contains("/explore"));
    }

    #[test]
    fn display_helpers() {
        assert_eq!(scaled(9999), "9999");
        assert_eq!(scaled(10_000), "10k");
        assert_eq!(scaled(1_000_000), "1.0M");
        assert_eq!(percent(1, 1000), "<1%");
        assert_eq!(percent(50, 100), "50%");
        // A provider's absurd count is a number to print, not an overflow.
        assert_eq!(percent(u64::MAX, 1), "1844674407370955161500%");
        assert_eq!(fullness(u64::MAX, 1), 100);
        assert!(failed("bash", "exit: 1\nboom"));
        assert!(!failed("bash", "exit: 0\nok"));
        assert!(failed("tools", "error: nope"));
        assert_eq!(mark("bash", "exit: 0\n").1, "✓");
        assert_eq!(mark("bash", "exit: 1\n").1, "✗");
        assert_eq!(detail("exit: 1\nboom\nmore"), "boom…");
        assert_eq!(oneline("a\nb", 10), "a…");
    }

    #[test]
    fn session_ids_are_32_hex_chars() {
        let id = startup::session_id();
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn model_selection_resolves_provider_and_bare_id() {
        let provider = Provider {
            name: "p".into(),
            fields: serde_json::json!({}),
            cfg: config::ProviderConfig {
                session_field: None,
                max_tokens: None,
                max_tokens_field: None,
                store: None,
                name: "p".into(),
                base_url: "http://p".into(),
                api_key_env: None,
                models_url: None,
                session_header: None,
                prompt_cache_retention: None,
                stream_usage: None,
                thinking: Vec::new(),
            },
            ep: http::parse_url("http://p").unwrap(),
            key: None,
            headers: Vec::new(),
            models: vec![api::ModelInfo {
                id: "m".into(),
                context: Some(100),
            }],
        };
        assert_eq!(
            startup::find(std::slice::from_ref(&provider), "p/m"),
            Some((0, "m".into()))
        );
        assert_eq!(
            startup::find(std::slice::from_ref(&provider), "m"),
            Some((0, "m".into()))
        );
        assert_eq!(
            startup::resolve(
                std::slice::from_ref(&provider),
                [Some("p/m"), None, None],
                &mut None
            ),
            (0, "m".into())
        );
        assert_eq!(
            startup::resolve(
                std::slice::from_ref(&provider),
                [Some("missing"), Some("p/m"), None],
                &mut None
            ),
            (0, "m".into())
        );
    }

    fn test_provider() -> Provider {
        Provider {
            fields: serde_json::json!({}),
            name: "p".into(),
            cfg: config::ProviderConfig {
                session_field: None,
                max_tokens: None,
                max_tokens_field: None,
                store: None,
                name: "p".into(),
                base_url: "http://p".into(),
                api_key_env: None,
                models_url: None,
                session_header: None,
                prompt_cache_retention: None,
                stream_usage: None,
                thinking: Vec::new(),
            },
            ep: http::parse_url("http://p").unwrap(),
            key: None,
            headers: Vec::new(),
            models: vec![api::ModelInfo {
                id: "m".into(),
                context: Some(100),
            }],
        }
    }

    #[test]
    fn session_switches_model_and_new_session() {
        let _guard = crate::tools::TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut session = Session {
            used: Some(10),
            picks: vec!["old".into()],
            ..bare_session()
        };
        let info = ui::info_text(&session.set_model(0, "m".into(), Scope::Dir));
        assert!(info.contains("p/m"), "{info}");
        assert_eq!(session.used, None);
        assert_eq!(session.state.model.as_deref(), Some("p/m"));
        session.new_session(None);
        assert!(session.picks.is_empty());
        assert_eq!(session.messages.all().len(), 2);
        assert_eq!(session.messages.all()[0]["content"].as_str(), Some("s"));
    }

    #[test]
    fn a_global_choice_becomes_the_default_and_drops_the_directorys_pin() {
        state::testenv::home("model-default", |home| {
            let cwd = home.join("work");
            std::fs::create_dir_all(&cwd).unwrap();
            let mut session = Session {
                state: state::load(&cwd),
                ..bare_session()
            };
            session.set_model(0, "m".into(), Scope::Dir);
            assert_eq!(state::load(&cwd).model.as_deref(), Some("p/m"));

            // The default a directory with no pin starts on; this directory's
            // pin would shadow it, so it goes.
            session.set_model(0, "m".into(), Scope::Global);
            assert_eq!(state::load_default().model.as_deref(), Some("p/m"));
            assert_eq!(state::load(&cwd).model, None);
            assert!(session.warning.is_none());
        });
    }

    #[test]
    fn summaries_and_session_rows() {
        let meta = sessions::Meta {
            id: "abc123".into(),
            created: 0,
            updated: 0,
            title: "Title".into(),
            summary: String::new(),
            messages: 3,
            archived: true,
            compact_at: None,
        };
        assert_eq!(session_title(&meta), "Title");
        assert!(session_row(&meta).contains("Title"));
        assert!(session_row(&meta).contains("zip"));
    }

    #[test]
    fn call_and_shell_lines_are_compact() {
        let read = call_line(
            &api::ToolCall {
                id: "1".into(),
                name: "read".into(),
                arguments: "{\"path\":\"src/ui.rs\",\"offset\":2,\"limit\":3}".into(),
            },
            true,
        );
        let text = plain_text(&read);
        assert!(text.contains("read"));
        assert!(text.contains("src/ui.rs"));
        assert!(text.contains("2+3"));
        let edit = call_line(
            &api::ToolCall {
                id: "2".into(),
                name: "edit".into(),
                arguments: "{\"path\":\"src/ui.rs\",\"old\":\"a\\nb\",\"new\":\"c\"}".into(),
            },
            false,
        );
        let text = plain_text(&edit);
        assert!(text.contains("src/ui.rs"));
        assert!(text.contains("2→1 lines"));
        // A font that lacks the glyph draws it wide: the second space is the
        // cell its ink covers, so the name keeps its gap.
        let about = call_line(
            &api::ToolCall {
                id: "3".into(),
                name: "about".into(),
                arguments: "{}".into(),
            },
            false,
        );
        assert_eq!(plain_text(&about), "ℹ  about");
        let write = call_line(
            &api::ToolCall {
                id: "4".into(),
                name: "write".into(),
                arguments: r#"{"path":"a.txt"}"#.into(),
            },
            false,
        );
        assert_eq!(plain_text(&write), "✚  write(a.txt)");
        let shell = shell_line("echo hi", false);
        assert!(plain_text(&shell).contains("echo hi"));
    }

    /// The pending row's shell line carries no glyph: the spinner in front of
    /// it already marks the row, and a `▷` the command itself typed is the
    /// user's, not the row's.
    #[test]
    fn the_pending_shell_row_carries_the_command_alone() {
        assert_eq!(shell_status("echo hi"), "echo hi");
        assert_eq!(shell_status("echo ▷ hi"), "echo ▷ hi");
        // A script is still one row, and still cut.
        assert_eq!(shell_status("cd src\nmake"), "cd src…");
        assert_eq!(shell_status(""), "");
    }

    /// A script is one row: its first line, the mark on it, and a click opens
    /// the whole command; the pending row keeps one line too.
    #[test]
    fn a_multi_line_command_collapses_to_one_row() {
        let script = "cd \"$TMPDIR\"\ncat > a.py <<'EOF'\n\tprint(1)\nEOF\npython3 a.py";
        let call = api::ToolCall {
            id: "1".into(),
            name: "bash".into(),
            arguments: json!({ "command": script }).to_string(),
        };
        let rows = marked(call_rows(&call, Some(true), None), (Paint::Green, "✓"));
        assert_eq!(plain_rows(&rows), "▷ cd \"$TMPDIR\"… ✓");
        assert_eq!(plain_text(&call_line(&call, true)), "▷ cd \"$TMPDIR\"…");
        let open = command_opens(script).unwrap();
        assert_eq!(open.title, "▷ bash");
        assert_eq!(open.text, script.replace('\t', "    "));
    }

    #[test]
    fn channel_sink_emits_text_and_hidden_thoughts() {
        let (tx, rx) = mpsc::channel();
        let mut sink = ChannelSink {
            tx,
            out: TextSink::default(),
            thoughts: Arc::new(AtomicBool::new(false)),
            thought: None,
            showing: false,
        };
        sink.reasoning("think");
        sink.text("hi");
        sink.end_round();
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert!(events.iter().any(|event| matches!(event, Event::Status(_))));
        assert!(events
            .iter()
            .any(|event| matches!(event, Event::Printed(_))));
        assert!(events
            .iter()
            .any(|event| matches!(event, Event::Thought(_))));
    }

    #[test]
    fn channel_sink_takes_a_thoughts_flip_on_the_next_chunk() {
        let (tx, rx) = mpsc::channel();
        let thoughts = Arc::new(AtomicBool::new(true));
        let mut sink = ChannelSink {
            tx,
            out: TextSink::default(),
            thoughts: thoughts.clone(),
            thought: None,
            showing: false,
        };
        sink.reasoning("shown");
        thoughts.store(false, Ordering::Relaxed);
        sink.reasoning("hidden");
        thoughts.store(true, Ordering::Relaxed);
        sink.reasoning("again");
        let mut shown = String::new();
        while let Ok(event) = rx.try_recv() {
            if let Event::Thought(text) = event {
                shown.push_str(&text);
            }
        }
        // The shown part's paragraph ends before the duration line, and the
        // duration line is its own paragraph above what is shown next.
        assert!(shown.starts_with("shown\n\nThought ("), "{shown:?}");
        assert!(shown.ends_with("s)\n\nagain"), "{shown:?}");
        assert!(!shown.contains("hidden"), "{shown:?}");
    }

    #[test]
    fn skills_appear_in_listing_commands_and_new_history() {
        let skill = skills::Skill {
            name: "demo".into(),
            description: "demo skill".into(),
            file: std::path::PathBuf::from("/repo/.agents/skills/demo/SKILL.md"),
            scope: skills::Scope::Project,
            allowed_tools: vec!["Read".into()],
            hidden: false,
        };
        let session = Session {
            skills: vec![skill],
            ..bare_session()
        };
        assert!(
            slash::complete("/skill:", "/skill:".len(), &session.snapshot())
                .contains(&"/skill:demo".to_string())
        );
        let listing = session.skill_listing();
        assert!(listing.contains("demo"));
        assert!(listing.contains("tools: Read"));
        let base = session.messages.all();
        assert_eq!(base.len(), 2, "the prompt and the mode note");
        assert_eq!(base[0]["content"].as_str(), Some("s"));
    }

    /// A session with a system prompt and nothing else, for the fields that do
    /// not need a terminal or a directory.
    fn bare_session() -> Session {
        let messages = Messages::new(
            json!({ "role": "system", "content": "s" }),
            tools::Mode::Explore,
            None,
        );
        Session {
            one: None,
            state: state::State::default(),
            no_session: false,
            ended: false,
            compact_failed: None,
            providers: vec![test_provider()],
            provider: 0,
            model: "m".into(),
            thinking: None,
            shape: None,
            conflicts: Vec::new(),
            mode: tools::Mode::Explore,
            used: None,
            cached: 0,
            cache_write: 0,
            used_bytes: 0,
            speed: None,
            messages,
            sid: "abc".into(),
            store: None,
            startup: Vec::new(),
            picks: Vec::new(),
            naming: None,
            warning: None,
            skills: Vec::new(),
            cfg_thinking: Vec::new(),
            notify: None,
            setup: false,
            joining: None,
        }
    }

    #[test]
    fn the_history_size_is_counted_as_the_history_grows() {
        let mut session = bare_session();
        session.record(json!({ "role": "user", "content": "hi" }));
        session.set_mode(tools::Mode::Normal);
        assert_eq!(
            session.messages.bytes(),
            store::history_bytes(session.messages.all())
        );
        // The estimate the info row falls back to is that sum plus the tools
        // every request carries, four to a token.
        let estimate = (session.messages.bytes() + tools::definitions_bytes()) / 4;
        assert!(
            session.fill().0.starts_with(&scaled(estimate)),
            "{} of {}",
            session.fill().0,
            session.messages.bytes()
        );
        // A replacement re-counts rather than carrying the old sum.
        let grown = session.messages.bytes();
        session.messages.restart(session.mode, None, Vec::new());
        assert!(session.messages.bytes() < grown);
        assert_eq!(
            session.messages.bytes(),
            store::history_bytes(session.messages.all())
        );
    }

    #[test]
    fn a_weaker_sandbox_joins_the_history() {
        let system = json!({ "role": "system", "content": "s" });
        let held = Messages::new(system.clone(), tools::Mode::Explore, None);
        assert_eq!(held.all().len(), 2, "the prompt and the mode note");
        let weak = Messages::new(
            system,
            tools::Mode::Explore,
            Some("sandbox: Landlock is unavailable"),
        );
        assert_eq!(weak.all().len(), 3);
        assert_eq!(weak.all()[2]["role"], "user");
        assert_eq!(weak.all()[2]["content"], "sandbox: Landlock is unavailable");
        assert!(
            weak.conversation().is_empty(),
            "the caveat is not the conversation"
        );
    }

    #[test]
    fn session_info_and_mode_note() {
        let mut session = bare_session();
        assert!(info_text(&session).contains("p/m"));
        assert_eq!(session.context(), Some(100));
        assert!(session.fill().0.contains("100"));
        session.set_mode(tools::Mode::Normal);
        assert!(!session.mode.explore());
        assert_eq!(session.messages.conversation().len(), 1, "the flip's note");
        session.record(json!({ "role": "user", "content": "hi" }));
        assert_eq!(session.messages.conversation().len(), 2);
        session.warn("careful".into());
        session.flush_warnings(None);
    }

    #[test]
    fn no_session_writes_nothing_under_the_state_tree() {
        state::testenv::home("no-session-write", |home| {
            let cwd = home.join("work");
            std::fs::create_dir_all(&cwd).unwrap();
            let mut session = Session {
                state: state::load(&cwd),
                no_session: true,
                ..bare_session()
            };
            session.set_model(0, "m".into(), Scope::Dir);
            session.keep_history("a line");
            session.save_defaults(&state::Defaults::default()).unwrap();
            assert!(
                !state::root().unwrap().exists(),
                "the state tree was touched"
            );
            // The same pick without the flag is written.
            session.no_session = false;
            session.set_model(0, "m".into(), Scope::Dir);
            assert_eq!(state::load(&cwd).model.as_deref(), Some("p/m"));
        });
    }

    #[test]
    fn the_session_name_is_the_title_or_the_first_request() {
        let meta = sessions::Meta::new("abc");
        let mut session = Session {
            mode: tools::Mode::Normal,
            store: {
                let mut store = Store::fresh(std::env::temp_dir(), "abc");
                store.meta = Some(meta);
                Some(store)
            },
            ..bare_session()
        };
        // Untitled and empty history: no name, and the info row starts with
        // the model — the name has a corner of its own.
        assert_eq!(session.title(), None);
        assert!(
            info_text(&session).starts_with("p/m"),
            "{}",
            info_text(&session)
        );
        // The first request stands in until the model names the session; a
        // mode note or a shell line is not a request.
        session.messages.restart(
            session.mode,
            None,
            vec![
                json!({ "role": "user", "content": "$ !ls\nfile" }),
                json!({ "role": "user", "content": "why is the row blank" }),
            ],
        );
        assert_eq!(session.title().as_deref(), Some("why is the row blank"));
        // A generated title wins over the prompt.
        session.store.as_mut().unwrap().meta.as_mut().unwrap().title = "Fix the status row".into();
        assert_eq!(session.title().as_deref(), Some("Fix the status row"));
        // A title of spaces is no title: the prompt is back.
        session.store.as_mut().unwrap().meta.as_mut().unwrap().title = "  ".into();
        assert_eq!(session.title().as_deref(), Some("why is the row blank"));
    }

    #[test]
    fn the_info_row_names_the_directory_left_of_the_model() {
        // `dir_label` reads `HOME` itself, so the test holds the environment
        // still: a scratch home another test writes between the two reads is
        // a path neither of them meant.
        state::testenv::home("info-row-dir", |home| {
            let mut session = bare_session();
            session.state.cwd = home.join("work");
            let text = info_text(&session);
            assert!(text.starts_with("~/work  ·  p/m"), "{text}");
            // The home directory itself is the one path with nothing after the
            // `~`, and a path outside it keeps its own name.
            session.state.cwd = home.to_path_buf();
            let text = info_text(&session);
            assert!(text.starts_with("~  ·  p/m"), "{text}");
            session.state.cwd = std::path::PathBuf::from("/tmp/x");
            let text = info_text(&session);
            assert!(text.starts_with("/tmp/x  ·  p/m"), "{text}");
            // A session with no working directory has nothing to say: the row
            // starts at the model, with no empty piece and no stray separator.
            session.state.cwd = std::path::PathBuf::new();
            let text = info_text(&session);
            assert!(text.starts_with("p/m"), "{text}");
            // A sibling whose name starts with the home path is not under it.
            let sibling = std::path::PathBuf::from(format!("{}-old", home.display()));
            assert_eq!(dir_label(&sibling), sibling.display().to_string());
        });
    }

    use crate::http::support::{reply, sse, Server};

    /// A session pointed at a loopback provider, with the two history
    /// messages every session starts with.
    fn session_at(server: &Server) -> Session {
        let mut session = bare_session();
        let provider = &mut session.providers[0];
        provider.ep = server.ep.clone();
        provider.models = vec![api::ModelInfo {
            id: "m".into(),
            context: Some(1000),
        }];
        session
    }

    /// The body of a captured request, without its headers.
    fn body_of(request: &str) -> String {
        request
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_string())
            .unwrap_or_else(|| request.to_string())
    }

    /// The pair a turn's events travel on.
    fn events() -> (Sender<Event>, Receiver<Event>) {
        mpsc::channel()
    }

    #[test]
    fn a_turn_streams_into_the_screen_and_the_history() {
        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"hel"}}]}"#,
            r#"{"choices":[{"delta":{"content":"lo"}}]}"#,
            r#"{"choices":[{"delta":{"content":"\n"}}]}"#,
            r#"{"usage":{"prompt_tokens":3,"completion_tokens":1}}"#,
            "[DONE]",
        ])]);
        let mut session = session_at(&server);
        let (tx, rx) = events();
        let mut screen = ui::Screen::test_screen(40, 20);

        let leftover = session
            .messages_turn("say hello", false, false, &tx, &rx, &mut screen)
            .unwrap();
        assert!(leftover.is_empty());
        assert_eq!(session.messages.conversation()[0]["content"], "say hello");
        assert_eq!(session.messages.conversation()[1]["role"], "assistant");
        assert_eq!(session.messages.conversation()[1]["content"], "hello\n");
        assert_eq!(session.used, Some(4), "the round counted its tokens");
        assert!(screen.status().is_empty(), "the pending row is cleared");
        let rows = screen.transcript();
        assert!(rows.iter().any(|row| row.contains("hello")), "{rows:?}");
    }

    /// A `/thoughts` queued behind this request already flipped what the
    /// transcript shows: the turn starts from the flip, not from the state
    /// its notice has yet to write.
    #[test]
    fn a_turn_starts_from_a_thoughts_flip_still_queued() {
        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"reasoning_content":"pondering\n"}}]}"#,
            r#"{"choices":[{"delta":{"content":"done\n"}}]}"#,
            "[DONE]",
        ])]);
        let mut session = session_at(&server);
        assert!(!session.state.thoughts);
        let (tx, rx) = events();
        let mut screen = ui::Screen::test_screen(40, 20);
        session
            .messages_turn("go", true, false, &tx, &rx, &mut screen)
            .unwrap();
        let rows = screen.transcript();
        assert!(rows.iter().any(|row| row.contains("pondering")), "{rows:?}");
        assert!(!session.state.thoughts, "the queued line writes it");
    }

    #[test]
    fn a_turn_that_calls_a_tool_shows_the_call_it_ran() {
        let server = Server::new(vec![
            sse(&[
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"about","arguments":"{}"}}]}}]}"#,
                "[DONE]",
            ]),
            sse(&[r#"{"choices":[{"delta":{"content":"done"}}]}"#, "[DONE]"]),
        ]);
        let mut session = session_at(&server);
        let (tx, rx) = events();
        let mut screen = ui::Screen::test_screen(60, 20);

        session
            .messages_turn("look it up", false, false, &tx, &rx, &mut screen)
            .unwrap();
        assert_eq!(
            session.messages.conversation()[1]["tool_calls"][0]["id"],
            "c1"
        );
        assert_eq!(session.messages.conversation()[2]["role"], "tool");
        let rows = screen.transcript();
        assert!(rows.iter().any(|row| row.contains("about")), "{rows:?}");
        assert!(rows.iter().any(|row| row.contains("done")), "{rows:?}");
    }

    #[test]
    fn a_refused_turn_is_reported_on_the_screen() {
        let server = Server::new(vec![reply("500 Server Error", &[], "it broke")]);
        let mut session = session_at(&server);
        let (tx, rx) = events();
        let mut screen = ui::Screen::test_screen(60, 20);

        let leftover = session
            .messages_turn("do it", false, false, &tx, &rx, &mut screen)
            .unwrap();
        assert!(leftover.is_empty());
        assert_eq!(
            session.messages.all().len(),
            3,
            "only the request was recorded"
        );
        let rows = screen.transcript();
        assert!(rows.iter().any(|row| row.contains("it broke")), "{rows:?}");
        assert!(
            rows.iter().any(|row| row.starts_with(" axe:")),
            "the failure is the binary's line, not the model's: {rows:?}"
        );
    }

    #[test]
    fn esc_asks_first_and_the_second_press_stops_the_turn() {
        let server = Server::new(vec![sse(&["[DONE]"])]);
        let mut session = session_at(&server);
        let (tx, rx) = events();
        let mut screen = ui::Screen::test_screen(60, 20);
        // Both presses are already waiting when the turn starts: the first
        // offers the interrupt, the second takes it.
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        tx.send(Event::Key(esc)).unwrap();
        tx.send(Event::Key(esc)).unwrap();

        session
            .messages_turn("stop me", false, false, &tx, &rx, &mut screen)
            .unwrap();
        let rows = screen.transcript();
        assert!(
            rows.iter().any(|row| row.contains("Turn interrupted")),
            "{rows:?}"
        );
    }

    #[test]
    fn a_cut_reply_says_so_in_the_transcript() {
        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"half"}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#,
            "[DONE]",
        ])]);
        let mut session = session_at(&server);
        let (tx, rx) = events();
        let mut screen = ui::Screen::test_screen(60, 20);
        session
            .messages_turn("go", false, false, &tx, &rx, &mut screen)
            .unwrap();
        let rows = screen.transcript();
        assert!(rows.iter().any(|row| row.contains("half")), "{rows:?}");
        assert!(
            rows.iter().any(|row| row.contains("length limit")),
            "the round is not a whole answer and says so: {rows:?}"
        );
        // The text before the cut is the model's, so the session keeps it.
        assert_eq!(session.messages.all().last().unwrap()["content"], "half");
    }

    #[test]
    fn a_paste_and_a_resize_reach_the_screen() {
        let server = Server::new(vec![sse(&["[DONE]"])]);
        let mut session = session_at(&server);
        let (tx, rx) = events();
        let mut screen = ui::Screen::test_screen(60, 20);
        tx.send(Event::Paste("pasted text".into())).unwrap();
        tx.send(Event::Resize).unwrap();
        tx.send(Event::Eof).unwrap();

        session
            .messages_turn("go", false, false, &tx, &rx, &mut screen)
            .unwrap();
        // The paste went into the line, which the turn never took: the event
        // loop is the only place it could land.
        assert_eq!(screen.take(), "pasted text");
        // The resize marked the screen: the turn's last repaint painted the
        // new geometry rather than trusting the dirty flag to stay down.
        screen.repaint();
        assert!(!screen.is_dirty(), "the repaint cleared it");
    }

    #[test]
    fn every_command_is_dispatched_by_name() {
        let mut session = bare_session();
        let mut console = Console::Stdout;
        assert!(matches!(session.dispatch("/exit", &mut console), Cmd::Exit));
        assert!(matches!(session.dispatch("", &mut console), Cmd::Continue));
        assert!(matches!(
            session.dispatch("/help", &mut console),
            Cmd::Continue
        ));
        assert!(matches!(
            session.dispatch("/new", &mut console),
            Cmd::Continue
        ));
        assert!(matches!(
            session.dispatch("/model", &mut console),
            Cmd::Continue
        ));
        assert!(matches!(
            session.dispatch("/model p/m", &mut console),
            Cmd::Continue
        ));
        assert!(matches!(
            session.dispatch("/model nope", &mut console),
            Cmd::Continue
        ));
        assert_eq!(session.model, "m", "an unknown spec changes nothing");
        assert!(matches!(
            session.dispatch("/thinking", &mut console),
            Cmd::Continue
        ));
        assert!(matches!(
            session.dispatch("/thinking off", &mut console),
            Cmd::Continue
        ));
        assert!(matches!(
            session.dispatch("/thinking nope", &mut console),
            Cmd::Continue
        ));
        assert!(matches!(
            session.dispatch("/thoughts", &mut console),
            Cmd::Continue
        ));
        assert!(session.state.thoughts);
        assert!(matches!(
            session.dispatch("/explore", &mut console),
            Cmd::Continue
        ));
        assert_eq!(session.mode, tools::Mode::Normal);
        assert!(matches!(
            session.dispatch("/sessions", &mut console),
            Cmd::Continue
        ));
        assert!(matches!(
            session.dispatch("/compact", &mut console),
            Cmd::Compact
        ));
        assert!(matches!(
            session.dispatch("/skills", &mut console),
            Cmd::Continue
        ));
        assert!(matches!(
            session.dispatch("/skill:none go", &mut console),
            Cmd::Continue
        ));
        assert!(matches!(
            session.dispatch("/bogus", &mut console),
            Cmd::Continue
        ));
        assert!(matches!(
            session.dispatch("!echo hi", &mut console),
            Cmd::Shell(command) if command == "echo hi"
        ));
        assert!(matches!(
            session.dispatch("a request", &mut console),
            Cmd::Turn(request) if request == "a request"
        ));
    }

    #[test]
    fn a_label_is_capital_and_its_value_is_not() {
        // A command leaves one line naming the setting, capital, then its
        // state: lowercase would read as prose, which a notice is not.
        state::testenv::home("label-capitals", |_home| {
            let mut session = bare_session();
            let mut screen = ui::Screen::test_screen(80, 12);
            let (_tx, rx) = std::sync::mpsc::channel();
            {
                let mut console = Console::Screen {
                    screen: &mut screen,
                    rx: &rx,
                };
                session.dispatch("/explore", &mut console);
                session.dispatch("/thoughts", &mut console);
                // Both `/thinking` arms: the bare line and a level that
                // `choose_level` applies.
                session.dispatch("/thinking", &mut console);
                session.dispatch("/thinking off", &mut console);
                session.dispatch("/model -g m", &mut console);
            }
            let rows = screen.transcript();
            for line in [
                "Explore: off",
                "Thoughts: on",
                "Thinking: default (not set)",
                "Thinking: off",
                "◦ Default model: p/m",
            ] {
                assert!(
                    rows.iter().any(|row| row.contains(line)),
                    "{line}: {rows:?}"
                );
            }
        });
    }

    /// `/new` from normal mode writes the explore note once, in the new
    /// history's base — not an "off" note followed by an "on" one.
    #[test]
    fn a_new_session_writes_one_explore_note() {
        let mut session = bare_session();
        session.set_mode(tools::Mode::Normal);
        let mut console = Console::Stdout;
        session.dispatch("/new", &mut console);
        let notes: Vec<String> = session
            .messages
            .all()
            .iter()
            .filter_map(|m| m["content"].as_str().map(str::to_string))
            .filter(|text| text.starts_with("explore mode"))
            .collect();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].starts_with("explore mode: on"), "{notes:?}");
        assert!(session.mode.explore());
    }

    #[test]
    fn a_new_session_begins_read_only_again() {
        let mut session = bare_session();
        let mut console = Console::Stdout;
        session.set_mode(tools::Mode::Normal);
        assert!(matches!(
            session.dispatch("/new", &mut console),
            Cmd::Continue
        ));
        assert_eq!(session.mode, tools::Mode::Explore);
        // The mode rides in the new history, once: a second `/new` starts with
        // the note it already has.
        let notes = |session: &Session| {
            session
                .messages
                .all()
                .iter()
                .filter(|message| {
                    message["content"].as_str() == Some(&*tools::Mode::Explore.note())
                })
                .count()
        };
        assert_eq!(notes(&session), 1);
        assert!(matches!(
            session.dispatch("/new", &mut console),
            Cmd::Continue
        ));
        assert_eq!(notes(&session), 1);
    }

    #[test]
    fn a_skill_that_is_loaded_becomes_the_turn() {
        let dir = crate::state::testenv::dir("main-skill");
        std::fs::create_dir_all(dir.join("demo")).unwrap();
        std::fs::write(
            dir.join("demo/SKILL.md"),
            "---\nname: demo\ndescription: a demo\n---\nDo the demo.\n",
        )
        .unwrap();
        let loaded = skills::scan(&[(dir.clone(), skills::Scope::Project)]);
        let mut session = bare_session();
        session.skills = loaded.skills;
        let mut console = Console::Stdout;
        match session.dispatch("/skill:demo run it", &mut console) {
            Cmd::Turn(text) => {
                assert!(text.contains("Do the demo."), "{text}");
                assert!(text.ends_with("run it"), "{text}");
            }
            _ => panic!("a loaded skill is a turn"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compacting_replaces_the_history_with_one_summary() {
        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"the summary"}}]}"#,
            "[DONE]",
        ])]);
        let mut session = session_at(&server);
        session.record(json!({ "role": "assistant", "content": "an answer" }));
        let before = session.messages.all().len();
        let mut console = Console::Stdout;

        assert!(session.compact(&mut console).is_none());
        // A history smaller than the kept tail is summarized whole: the base,
        // then the summary, and no verbatim tail.
        assert_eq!(
            session.messages.all().len(),
            3,
            "the base, then the summary"
        );
        assert!(session.messages.conversation()[0]["content"]
            .as_str()
            .unwrap()
            .contains("the summary"));
        assert!(session.messages.conversation()[0]["content"]
            .as_str()
            .unwrap()
            .starts_with(COMPACT_NOTE));
        assert_eq!(
            session.messages.bytes(),
            store::history_bytes(session.messages.all())
        );
        assert!(session.used.is_none(), "the old count is gone");
        assert_eq!(before, 3);
    }

    #[test]
    fn a_cancelled_compaction_is_not_reported_as_a_cut_summary() {
        // A provider that takes the request and never answers: the interrupt
        // is what ends the read, and the line says so.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                held.push(stream);
            }
        });
        let mut session = bare_session();
        session.providers[0].ep = http::parse_url(&format!("http://127.0.0.1:{port}")).unwrap();
        session.record(json!({ "role": "assistant", "content": "an answer" }));
        let before = session.messages.all().to_vec();
        let (tx, rx) = events();
        tx.send(down(KeyCode::Esc)).unwrap();
        tx.send(down(KeyCode::Esc)).unwrap();
        let mut screen = ui::Screen::test_screen(60, 20);
        let (left, cancelled) = session.compact_run(&mut Console::Screen {
            screen: &mut screen,
            rx: &rx,
        });
        assert!(left.is_none());
        assert!(cancelled, "the cancel is reported to the caller");
        assert_eq!(session.messages.all(), before, "the history is unchanged");
        let rows = screen.transcript();
        assert!(
            rows.iter().any(|row| row.contains("Compaction cancelled")),
            "{rows:?}"
        );
        drop(tx);
    }

    #[test]
    fn a_cancelled_auto_compaction_is_not_latched_as_a_failure() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                held.push(stream);
            }
        });
        let mut session = bare_session();
        session.providers[0].ep = http::parse_url(&format!("http://127.0.0.1:{port}")).unwrap();
        session.providers[0].models[0].context = Some(8_192);
        session.record(json!({ "role": "assistant", "content": "an answer" }));
        session.used = Some(8_000);
        session.used_bytes = session.messages.bytes();
        assert!(session.over_threshold("hi"));
        let before = session.messages.all().to_vec();
        let (tx, rx) = events();
        tx.send(down(KeyCode::Esc)).unwrap();
        tx.send(down(KeyCode::Esc)).unwrap();
        let mut screen = ui::Screen::test_screen(60, 20);
        let left = session.auto_compact(
            "hi",
            &mut Console::Screen {
                screen: &mut screen,
                rx: &rx,
            },
        );
        assert!(left.is_none());
        assert_eq!(session.messages.all(), before, "the history is unchanged");
        assert!(
            session.compact_failed.is_none(),
            "a cancel is not a failed request to latch on"
        );
        drop(tx);
    }

    #[test]
    fn a_cut_summary_does_not_replace_the_history() {
        // The provider ended the summary at its own limit: what came back is
        // part of a summary, so the session keeps the history it had.
        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"half a summary"}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#,
            "[DONE]",
        ])]);
        let mut session = session_at(&server);
        session.record(json!({ "role": "assistant", "content": "an answer" }));
        let before = session.messages.all().to_vec();
        let mut console = Console::Stdout;

        assert!(session.compact(&mut console).is_none());
        assert_eq!(session.messages.all(), before, "the session is unchanged");
        assert_eq!(session.messages.bytes(), store::history_bytes(&before));
    }

    #[test]
    fn a_compaction_asks_at_the_sessions_thinking_level_and_with_no_cap() {
        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"the summary"}}]}"#,
            "[DONE]",
        ])]);
        let mut session = session_at(&server);
        session.record(json!({ "role": "assistant", "content": "an answer" }));
        session.thinking = Some("high".into());
        session.providers[0].cfg.thinking =
            vec![("high".into(), json!({ "reasoning_effort": "high" }))];
        let mut console = Console::Stdout;

        assert!(session.compact(&mut console).is_none());
        let body = server.text();
        assert!(body.contains(r#""reasoning_effort":"high""#), "{body}");
        assert!(body.contains(r#""temperature":0.0"#), "{body}");
        assert!(!body.contains("max_tokens"), "{body}");
    }

    /// A turn is uncapped unless the provider config sets `max_tokens`, which
    /// travels under the field name the provider reads; a summary request
    /// stays uncapped whatever the config says.
    #[test]
    fn a_turn_carries_only_a_configured_ceiling_and_a_summary_none() {
        let provider = test_provider();
        let turn = request_body(&provider, None, None, true);
        assert!(turn.get("max_tokens").is_none(), "{turn}");
        let mut tuned = test_provider();
        tuned.cfg.max_tokens = Some(4096);
        tuned.cfg.max_tokens_field = Some("max_completion_tokens".into());
        let body = request_body(&tuned, None, None, true);
        assert_eq!(body["max_completion_tokens"], json!(4096));
        assert!(body.get("max_tokens").is_none(), "{body}");
        // Zero is no ceiling at all.
        let mut off = test_provider();
        off.cfg.max_tokens = Some(0);
        assert!(request_body(&off, None, None, true)
            .get("max_tokens")
            .is_none());
        // The provider's own fields travel with every request, the summary one
        // included; only the ceiling is a turn's.
        let mut fields = test_provider();
        fields.fields = json!({ "prompt_cache_key": "sid" });
        fields.cfg.store = Some(false);
        fields.fields["store"] = json!(false);
        let tool_less = tool_less_extra(&fields, None, None, 0.0);
        assert_eq!(tool_less["prompt_cache_key"], json!("sid"));
        assert_eq!(tool_less["store"], json!(false));
        assert_eq!(tool_less["temperature"], json!(0.0));
        assert!(tool_less.get("max_tokens").is_none(), "{tool_less}");
    }

    /// The fill is the measured request plus an estimate of what came after it,
    /// and the tools array when nothing was measured; the cache hit the provider
    /// counted is a piece beside it, never part of it.
    #[test]
    fn the_fill_measures_what_the_provider_counted_and_estimates_the_rest() {
        let mut session = bare_session();
        session.record(json!({ "role": "user", "content": "x".repeat(400) }));
        // Nothing measured: the history and the tools, four chars to a token.
        let estimate = (session.messages.bytes() + tools::definitions_bytes()) / 4;
        assert_eq!(session.used_tokens(), estimate);
        // Measured: the provider's number plus the growth since that request.
        session.used = Some(1000);
        session.used_bytes = session.messages.bytes();
        session.cached = 900;
        assert_eq!(session.used_tokens(), 1000);
        assert!(!session.fill().0.contains("cached"), "{}", session.fill().0);
        assert_eq!(
            session.cache(),
            Some((ui::Info::Cache, "900 cached".to_string()))
        );
        let grown = session.messages.bytes();
        session.record(json!({ "role": "user", "content": "y".repeat(400) }));
        // Exactly what the request grew by, four chars to a token.
        assert_eq!(
            session.used_tokens(),
            1000 + (session.messages.bytes() - grown) / 4
        );
    }

    /// pi's trigger: within the reserve of the window there is no room for the
    /// answer, so the session compacts before the request, not after it was
    /// refused. A configured ceiling larger than the reserve widens it.
    /// Without a window, or without an answer to summarize, it does not fire.
    #[test]
    fn the_compaction_trigger_fires_only_near_the_window() {
        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"the summary"}}]}"#,
            "[DONE]",
        ])]);
        let mut session = session_at(&server);
        session.providers[0].models[0].context = Some(200_000);
        assert!(!session.over_threshold(""), "nothing to summarize yet");
        session.record(json!({ "role": "assistant", "content": "an answer" }));
        assert!(!session.over_threshold(""), "the history is small");
        // A ceiling larger than the reserve is the room the answer needs.
        session.used = Some(150_000);
        session.used_bytes = session.messages.bytes();
        assert!(!session.over_threshold(""), "16K reserve fits");
        session.providers[0].cfg.max_tokens = Some(64_000);
        assert!(session.over_threshold(""), "64K ceiling does not");
        session.providers[0].cfg.max_tokens = None;
        // Within the reserve of the window: no room for the answer.
        session.providers[0].models[0].context = Some(8_192);
        session.used = Some(8_000);
        session.used_bytes = session.messages.bytes();
        assert!(session.over_threshold(""));
        // A model that does not say its window has no threshold to cross.
        session.providers[0].models[0].context = None;
        assert!(!session.over_threshold(""));
    }

    /// An automatic compaction that fails at a history is not retried on the
    /// next turn: the history and the count are unchanged, so the same
    /// summary request would be paid again.
    #[test]
    fn a_failed_auto_compaction_is_not_retried_until_the_history_grows() {
        let cut = sse(&[
            r#"{"choices":[{"delta":{"content":"half a summary"}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#,
            "[DONE]",
        ]);
        let whole = sse(&[
            r#"{"choices":[{"delta":{"content":"the summary"}}]}"#,
            "[DONE]",
        ]);
        let server = Server::new(vec![cut, whole]);
        let mut session = session_at(&server);
        session.record(json!({ "role": "assistant", "content": "an answer" }));
        session.providers[0].models[0].context = Some(8_192);
        session.used = Some(8_000);
        session.used_bytes = session.messages.bytes();
        assert!(session.over_threshold("hi"));
        let before = session.messages.all().to_vec();

        let mut console = Console::Stdout;
        assert!(session.auto_compact("hi", &mut console).is_none());
        assert_eq!(session.messages.all(), before, "the history is unchanged");
        assert!(session.compact_failed.is_some());
        // The next turn trips the same trigger, and skips without a request.
        assert!(session.auto_compact("hi", &mut console).is_none());
        assert_eq!(session.messages.all(), before);
        // Grown a lot, it tries again and succeeds.
        session.record(json!({ "role": "user", "content": "x".repeat(40_000) }));
        assert!(session.auto_compact("hi", &mut console).is_none());
        assert!(session.compact_failed.is_none(), "the retry succeeded");
        assert!(session.messages.conversation().iter().any(|m| m["content"]
            .as_str()
            .is_some_and(|t| t.contains("the summary"))));
    }

    /// The line about to be sent is not in the history, but it is in the
    /// request: a paste that would overflow the window compacts first.
    #[test]
    fn the_line_about_to_be_sent_counts_toward_the_threshold() {
        let mut session = bare_session();
        session.messages.restart(session.mode, None, Vec::new());
        session.record(json!({ "role": "assistant", "content": "an answer" }));
        session.providers[0].models = vec![api::ModelInfo {
            id: session.model.clone(),
            context: Some(100_000),
        }];
        session.used = Some(80_000);
        session.used_bytes = session.messages.bytes();
        assert!(!session.over_threshold("short"));
        assert!(session.over_threshold(&"x".repeat(20_000)));
    }

    /// `/compact --at N` puts the trigger where the user said, window or not,
    /// and the number lives on the session's sidecar so a resume reads it.
    #[test]
    fn a_session_compacts_at_the_threshold_it_was_given() {
        let dir = crate::state::testenv::dir("main-compact-at");
        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"x"}}]}"#,
            "[DONE]",
        ])]);
        let mut session = session_at(&server);
        session.store = Some(Store::fresh(dir.clone(), "abc123"));
        session.providers[0].models[0].context = None;
        // Before any message there is no sidecar to write: the threshold
        // waits in memory, and a session that never gets a message leaves no
        // phantom entry behind.
        session.set_compact_at(Some(300_000)).unwrap();
        assert!(
            !dir.join("abc123.json").exists(),
            "no sidecar before the first message"
        );
        assert_eq!(session.compact_at(), Some(300_000));
        // The first message writes the sidecar, threshold and all.
        session.record(json!({ "role": "assistant", "content": "an answer" }));
        let meta = sessions::Meta::load(&dir, "abc123").unwrap();
        assert_eq!(meta.compact_at, Some(300_000), "the sidecar keeps it");
        assert!(!session.over_threshold(""), "no window, the line is small");
        // A window that would trigger the window's own rule does not fire:
        // the threshold replaces the arithmetic, above it or below it.
        session.providers[0].models[0].context = Some(100_000);
        session.used = Some(95_000);
        session.used_bytes = session.messages.bytes();
        assert!(
            !session.over_threshold(""),
            "--at 300000 is above the window"
        );
        session.providers[0].models[0].context = None;
        session.used = Some(299_999);
        session.used_bytes = session.messages.bytes();
        assert!(session.over_threshold(""), "the line crosses 300000");
        session.set_compact_at(None).unwrap();
        assert!(!session.over_threshold(""), "back to the window's rule");
        let meta = sessions::Meta::load(&dir, "abc123").unwrap();
        assert_eq!(meta.compact_at, None, "the clear is written out too");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/new`, a resume and a model switch drop the count and the cache hit
    /// with it: the row must not show the last session's cache.
    #[test]
    fn a_count_is_dropped_with_its_cache_hit() {
        let _guard = crate::tools::TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut session = bare_session();
        session.used = Some(1_000);
        session.cached = 900;
        session.new_session(None);
        assert_eq!((session.used, session.cached), (None, 0));

        session.count(Some(turn::Measured {
            usage: api::Usage {
                prompt: 1_000,
                completion: 10,
                cached: 900,
                cache_write: 0,
                reasoning: 0,
                decode: Some(Duration::from_secs(1)),
            },
            bytes: session.messages.bytes(),
        }));
        // The row's speed: nine tokens after the first, in one second.
        assert!(info_text(&session).contains("9 t/s"));
        session.forget_count();
        assert_eq!(
            (session.used, session.cached, session.used_bytes),
            (None, 0, 0)
        );
    }

    /// A piped turn keeps the provider's count, so its compaction trigger reads
    /// a measurement rather than the byte estimate.
    #[test]
    fn a_piped_turn_keeps_the_count_it_was_given() {
        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"ok"}}]}"#,
            r#"{"usage":{"prompt_tokens":30,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":20}}}"#,
            "[DONE]",
        ])]);
        let mut session = session_at(&server);
        session.record(json!({ "role": "user", "content": "hi" }));
        let at_request = session.messages.bytes();
        let mut sink = PlainSink::default();
        session
            .turn(&mut sink, &http::Cancel::new(), false)
            .unwrap();
        assert_eq!(session.used, Some(32));
        assert_eq!(session.cached, 20);
        // The bytes of the round that reported the count, not of the turn's
        // end: the answer it just appended is estimated on top.
        assert_eq!(session.used_bytes, at_request);
        assert!(session.messages.bytes() > at_request);
    }

    /// A turn whose last round reports no count keeps the count it was given
    /// and adds an estimate of everything that arrived after that round.
    #[test]
    fn a_mixed_turn_counts_what_came_after_its_measured_round() {
        let server = Server::new(vec![
            sse(&[
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"about","arguments":"{}"}}]}}]}"#,
                r#"{"usage":{"prompt_tokens":30,"completion_tokens":2}}"#,
                "[DONE]",
            ]),
            sse(&[r#"{"choices":[{"delta":{"content":"ok"}}]}"#, "[DONE]"]),
        ]);
        let mut session = session_at(&server);
        session.record(json!({ "role": "user", "content": "hi" }));
        let mut sink = PlainSink::default();
        session
            .turn(&mut sink, &http::Cancel::new(), false)
            .unwrap();
        assert_eq!(session.used, Some(32));
        let after = session.messages.bytes() - session.used_bytes;
        assert!(after > 1000, "the tool result is past the round: {after}");
        assert_eq!(session.used_tokens(), 32 + after / 4);
    }

    /// A mode note in the kept tail is not written after the marker: the body
    /// never holds one, and a resume reads only the current mode's.
    #[test]
    fn a_compaction_never_writes_a_mode_note_into_the_body() {
        let dir = crate::state::testenv::dir("main-compact-note");
        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"the summary"}}]}"#,
            "[DONE]",
        ])]);
        let mut session = session_at(&server);
        session.store = Some(Store::fresh(dir.clone(), "abc123"));
        for at in 0..4 {
            session.record(json!({ "role": "user", "content": format!("question {at}") }));
            session.record(json!({ "role": "assistant", "content": "x".repeat(40_000) }));
            if at == 2 {
                // A flip inside what the tail will keep.
                session.set_mode(session.mode.flip());
            }
        }
        let mut console = Console::Stdout;
        assert!(session.compact(&mut console).is_none());
        assert!(session.messages.all().len() > 3, "a tail was kept");
        assert!(
            !session
                .messages
                .conversation()
                .iter()
                .any(prompt::is_mode_note),
            "only the base carries the mode"
        );

        let mut meta = sessions::Meta::load(&dir, "abc123").unwrap();
        let mut warnings = Vec::new();
        let replayed = sessions::load_messages(&dir, &mut meta, &mut warnings).unwrap();
        assert!(!replayed.iter().any(prompt::is_mode_note), "{replayed:?}");
        assert_eq!(
            replayed,
            session.messages.conversation(),
            "resume matches the live history"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_with_nothing_answered_has_nothing_to_compact() {
        let mut session = bare_session();
        let mut console = Console::Stdout;
        assert!(session.compact(&mut console).is_none());
        assert!(
            session.messages.conversation().is_empty(),
            "nothing replaced"
        );
    }

    #[test]
    fn a_title_request_is_read_from_the_two_lines_it_asks_for() {
        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"TITLE: A short title\n"}}]}"#,
            r#"{"choices":[{"delta":{"content":"SUMMARY: One sentence.\n"}}]}"#,
            "[DONE]",
        ])]);
        let provider = Provider {
            ep: server.ep.clone(),
            ..test_provider()
        };
        let text = title_request(
            &provider,
            "m",
            None,
            None,
            "the request",
            "the answer",
            &http::Cancel::new(),
        )
        .unwrap();
        assert_eq!(
            summary::parse_naming(&text),
            Some(("A short title".to_string(), "One sentence.".to_string()))
        );
        assert!(server
            .text()
            .contains("\"content\":\"User: the request\\nAssistant: the answer\""));
    }

    #[test]
    fn a_cut_title_reply_is_refused_so_the_first_request_stands_in() {
        let server = Server::new(vec![sse(&[
            r#"{"choices":[{"delta":{"content":"TITLE: Fix the par"}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#,
            "[DONE]",
        ])]);
        let provider = Provider {
            ep: server.ep.clone(),
            ..test_provider()
        };
        // A cut reply is half a title, as `/compact` treats a cut summary.
        assert_eq!(
            title_request(
                &provider,
                "m",
                None,
                None,
                "the request",
                "the answer",
                &http::Cancel::new(),
            ),
            None
        );
    }

    #[test]
    fn a_finished_title_is_applied_at_the_next_poll() {
        let dir = crate::state::testenv::dir("main-naming");
        let mut session = bare_session();
        session.store = Some(Store::fresh(dir.clone(), "abc123"));
        session.record(json!({ "role": "user", "content": "fix the parser" }));
        let (tx, rx) = mpsc::channel();
        tx.send(Some(("Named".to_string(), "Summary".to_string())))
            .unwrap();
        session.naming = Some(Naming {
            rx,
            cancel: Arc::new(http::Cancel::new()),
        });
        let mut screen = ui::Screen::test_screen(60, 20);
        session.poll_naming(Some(&mut screen));
        let meta = session.store.as_ref().unwrap().meta.as_ref().unwrap();
        assert_eq!(meta.title, "Named");
        assert_eq!(meta.summary, "Summary");
        assert!(session.naming.is_none());

        // A poll with nothing to apply does nothing.
        session.poll_naming(None);
        // A thread that answered nothing ends the wait.
        let (tx, rx) = mpsc::channel();
        tx.send(None).unwrap();
        session.naming = Some(Naming {
            rx,
            cancel: Arc::new(http::Cancel::new()),
        });
        session.poll_naming(None);
        assert!(session.naming.is_none());
        // So does one that died.
        let (tx, rx) = mpsc::channel::<Option<(String, String)>>();
        drop(tx);
        session.naming = Some(Naming {
            rx,
            cancel: Arc::new(http::Cancel::new()),
        });
        session.poll_naming(None);
        assert!(session.naming.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_resumed_history_is_replayed_into_the_transcript() {
        let mut session = bare_session();
        session.state.thoughts = true;
        // A compacted body opens with the summary. It was printed when it was
        // made; a resume starts from it, so the replay leaves it out.
        session.messages.push(json!({
            "role": "user",
            "content": format!("{COMPACT_NOTE}\n\nthe summary the model carries")
        }));
        session
            .messages
            .push(json!({ "role": "user", "content": "fix it" }));
        session.messages.push(json!({
            "role": "assistant",
            "content": "looking",
            "reasoning_content": "a thought",
            "tool_calls": [{
                "id": "c1",
                "type": "function",
                "function": { "name": "read", "arguments": "{\"path\":\"x\"}" }
            }]
        }));
        session.messages.push(json!({
            "role": "tool",
            "tool_call_id": "c1",
            "content": "error: read x: no such file"
        }));
        let mut screen = ui::Screen::test_screen(60, 30);
        session.replay(&mut screen, &[]);
        let rows = screen.transcript();
        assert!(rows.iter().any(|row| row.contains("fix it")), "{rows:?}");
        assert!(
            !rows
                .iter()
                .any(|row| row.contains("the summary the model carries")),
            "a resume does not print the summary again: {rows:?}"
        );
        assert!(rows.iter().any(|row| row.contains("looking")), "{rows:?}");
        assert!(rows.iter().any(|row| row.contains("a thought")), "{rows:?}");
        assert!(rows.iter().any(|row| row.contains("read")), "{rows:?}");
        assert!(
            rows.iter().any(|row| row.contains("no such file")),
            "a failed call carries its reason: {rows:?}"
        );
    }

    /// A resumed session draws a child session's call as the block it was,
    /// from the display-only record the body carries, and a click on either
    /// of its rows opens the child's answer and its trace. The record here is
    /// one written when `agent` still blocked the turn: a child is a `bg` task
    /// now and its record carries the task id alone.
    #[test]
    fn a_replayed_child_session_row_opens_its_answer_and_trace() {
        use ratatui::crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        let mut session = bare_session();
        session
            .messages
            .push(json!({ "role": "user", "content": "delegate" }));
        session.messages.push(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "c1",
                "type": "function",
                "function": { "name": "agent", "arguments": "{\"prompt\":\"do it\"}" }
            }]
        }));
        session.messages.push(json!({
            "role": "tool",
            "tool_call_id": "c1",
            "content": "the answer"
        }));
        let run = tools::AgentRun {
            prompt: "do it".into(),
            cwd: "/w".into(),
            model: "m/m".into(),
            explore: true,
            seconds: 3.0,
            answer: "the answer".into(),
            trace: "  ℹ  about ✓".into(),
            failed: false,
            background: None,
        };
        let subagents = vec![run.record("c1")];
        let mut screen = ui::Screen::test_screen(60, 30);
        session.replay(&mut screen, &subagents);
        screen.repaint();
        let rows = screen.transcript();
        assert!(
            rows.iter()
                .any(|row| row.contains("⏺  agent (do it, m/m, 3s)")),
            "{rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("→ the answer")),
            "{rows:?}"
        );
        // A click on the row opens it in place, with the trace under its rule.
        // The row is found on the screen the buffer holds, which is where a
        // click lands.
        let width = 60usize;
        let buffer = screen.test_buffer();
        let row = (0..30u16)
            .find(|row| {
                let at = *row as usize * width;
                buffer.content[at..at + width]
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .contains("agent")
            })
            .expect("the row on screen");
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            screen.mouse(MouseEvent {
                kind,
                column: 4,
                row,
                modifiers: KeyModifiers::NONE,
            });
        }
        // What the open row holds — the answer and the trace under a rule — is
        // `render::agent_opens`'s own test; here the record is what reaches
        // the screen, and the click is what opens it.
        assert!(screen.detail_open(), "the click opened the row in place");
        let _ = screen.apply_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!screen.detail_open());
    }

    #[test]
    fn a_long_session_replay_says_what_it_left_out() {
        let mut session = bare_session();
        for i in 0..110 {
            session
                .messages
                .push(json!({ "role": "user", "content": format!("line {i}") }));
        }
        let mut screen = ui::Screen::test_screen(60, 30);
        session.replay(&mut screen, &[]);
        let rows = screen.transcript();
        assert!(
            rows.iter().any(|row| row.contains("earlier messages")),
            "{rows:?}"
        );
        assert!(rows.iter().any(|row| row.contains("line 109")), "{rows:?}");
        assert!(!rows.iter().any(|row| row.contains("line 0")), "{rows:?}");
    }

    #[test]
    fn a_shell_line_joins_the_history_without_a_turn() {
        let mut session = bare_session();
        let result = session.run_shell("echo hi");
        assert!(result.contains("hi"), "{result}");
        let last = session.messages.all().last().unwrap();
        assert_eq!(last["role"], "user");
        assert!(last["content"].as_str().unwrap().starts_with("$ echo hi"));
    }

    #[test]
    fn the_banner_prints_a_plain_mark_when_the_terminal_is_narrow() {
        // No terminal in the test: the width is unknown and the block logo is
        // the fallback, and the notes follow it, one blank row under it.
        let mut log = startup::StartLog::default();
        startup::banner(&mut log, &["a note".to_string()]);
        let rows: Vec<String> = log
            .lines()
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        assert_eq!(rows.len(), 5, "{rows:?}");
        assert!(rows[0].starts_with(" ▄▄▄"), "{rows:?}");
        assert!(rows[1].contains(env!("CARGO_PKG_VERSION")), "{rows:?}");
        assert_eq!(rows[3], "", "{rows:?}");
        assert_eq!(rows[4], "a note", "{rows:?}");
        // No notes is the logo alone.
        let mut log = startup::StartLog::default();
        startup::banner(&mut log, &[]);
        assert_eq!(log.lines().len(), 3);
    }

    fn down(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    /// One session on disk, under the directory `Store` keeps its bodies in.
    fn stored_session(dir: &std::path::Path, id: &str, title: &str, line: &str) {
        let mut meta = sessions::Meta::new(id);
        meta.title = title.to_string();
        meta.updated = 10;
        meta.save(dir).unwrap();
        let mut log = sessions::Log::open(dir, id).unwrap();
        log.append(&json!({ "role": "user", "content": line }))
            .unwrap();
    }

    #[test]
    fn a_shell_command_runs_behind_a_live_prompt() {
        let server = Server::new(Vec::new());
        let mut session = session_at(&server);
        let (_tx, rx) = events();
        let mut screen = ui::Screen::test_screen(60, 20);

        let leftover = session.shell("echo sous", &mut screen, &rx);
        assert!(leftover.is_none());
        let last = session.messages.all().last().unwrap();
        assert_eq!(last["role"], "user");
        let content = last["content"].as_str().unwrap();
        // The header sits on its own line under the command: the same bytes
        // whether the run had a screen or a pipe.
        assert!(content.starts_with("$ echo sous\nexit: 0"), "{content}");
        assert!(content.contains("sous"), "{content}");
        assert!(session.used.is_none(), "the count is an estimate again");
        let rows = screen.transcript();
        // The same line a tool call leaves: what ran, with one glyph, and the
        // command's own words under it — the `exit: 0` header the glyph has
        // just said is not repeated.
        assert!(
            rows.iter().any(|row| row.contains("▷ echo sous ✓")),
            "{rows:?}"
        );
        assert!(!rows.iter().any(|row| row.contains("exit:")), "{rows:?}");
        assert!(rows.iter().any(|row| row.contains("sous")), "{rows:?}");
    }

    #[test]
    fn one_escape_offers_and_two_stop_a_command() {
        // One press asks, and the work is left alone.
        let cancel = http::Cancel::new();
        let (tx, rx) = events();
        tx.send(down(KeyCode::Esc)).unwrap();
        let mut screen = ui::Screen::test_screen(60, 20);
        thread::scope(|scope| {
            let handle = scope.spawn(|| 1u32);
            let mut shown = Shown::default();
            let (joined, queued) = pump(&mut screen, &rx, &cancel, handle, &mut shown, &mut false);
            assert_eq!(joined, Some(1));
            assert!(queued.is_none());
            assert!(!shown.explore);
        });
        assert!(!cancel.cancelled(), "one press offers, it does not stop");
        drop(tx);

        // A key between the presses withdraws the offer.
        let cancel = http::Cancel::new();
        let (tx, rx) = events();
        tx.send(down(KeyCode::Esc)).unwrap();
        tx.send(down(KeyCode::Char('q'))).unwrap();
        tx.send(down(KeyCode::Esc)).unwrap();
        let mut screen = ui::Screen::test_screen(60, 20);
        thread::scope(|scope| {
            let handle = scope.spawn(|| 1u32);
            pump(
                &mut screen,
                &rx,
                &cancel,
                handle,
                &mut Shown::default(),
                &mut false,
            );
        });
        assert!(!cancel.cancelled(), "the typing withdrew the offer");
        drop(tx);

        // Two presses in a row stop it.
        let cancel = http::Cancel::new();
        let (tx, rx) = events();
        tx.send(down(KeyCode::Esc)).unwrap();
        tx.send(down(KeyCode::Esc)).unwrap();
        let mut screen = ui::Screen::test_screen(60, 20);
        thread::scope(|scope| {
            let handle = scope.spawn(|| 1u32);
            pump(
                &mut screen,
                &rx,
                &cancel,
                handle,
                &mut Shown::default(),
                &mut false,
            );
        });
        assert!(cancel.cancelled());
        drop(tx);

        // Shift+Tab while the work runs shows at once, and comes back for the
        // caller to apply once it is over; a second press undoes the first.
        let cancel = http::Cancel::new();
        let (tx, rx) = events();
        tx.send(down(KeyCode::BackTab)).unwrap();
        let mut screen = ui::Screen::test_screen(60, 20);
        let mut shown = Shown::default();
        thread::scope(|scope| {
            let handle = scope.spawn(|| 1u32);
            pump(&mut screen, &rx, &cancel, handle, &mut shown, &mut false);
        });
        assert!(shown.explore, "the mode switch is not dropped");
        tx.send(down(KeyCode::BackTab)).unwrap();
        thread::scope(|scope| {
            let handle = scope.spawn(|| 1u32);
            pump(&mut screen, &rx, &cancel, handle, &mut shown, &mut false);
        });
        assert!(!shown.explore, "two presses are no switch");
        drop(tx);
    }

    #[test]
    fn the_line_loop_stops_only_with_nothing_left_and_no_input() {
        let mut pending = VecDeque::new();
        assert!(!done(&pending, false), "input is still there");
        assert!(done(&pending, true), "nothing queued and no input: done");
        pending.push_back("line".to_string());
        assert!(
            !done(&pending, true),
            "a line a turn handed back still runs"
        );
        assert!(!done(&pending, false));
    }

    #[test]
    fn a_switch_during_a_turn_shows_now_and_lands_at_the_boundary() {
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let cancel = http::Cancel::new();
        let mut screen = ui::Screen::test_screen(60, 20);
        let row = vec![(ui::Info::Selection, "m".to_string())];
        let mut read_only = row.clone();
        read_only.push((ui::Info::Mode, "read-only".to_string()));
        let mut held = TurnState {
            shown: Shown::new(false, [row, read_only]),
            ..TurnState::default()
        };
        let mut used = None;
        let tab = || Event::Key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));

        // The prompt flips at once; the turn has taken nothing yet.
        held.event(tab(), &mut screen, &queue, &cancel, &mut used);
        assert!(held.shown.explore);
        assert_eq!(held.applied, None);
        // A second press undoes it before any boundary sees it.
        held.event(tab(), &mut screen, &queue, &cancel, &mut used);
        assert!(!held.shown.explore);

        // The turn took a switch: the line lands where the model read it.
        held.event(tab(), &mut screen, &queue, &cancel, &mut used);
        held.event(
            Event::Mode(tools::Mode::Explore, vec!["mcp t: gone".into()]),
            &mut screen,
            &queue,
            &cancel,
            &mut used,
        );
        assert_eq!(held.applied, Some(tools::Mode::Explore));
        let rows = screen.transcript();
        assert!(rows.iter().any(|r| r.contains("Explore: on")), "{rows:?}");
        assert!(rows.iter().any(|r| r.contains("mcp t: gone")), "{rows:?}");
    }

    #[test]
    fn end_of_input_stops_a_turn_and_says_so() {
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let cancel = http::Cancel::new();
        let mut screen = ui::Screen::test_screen(60, 20);
        let mut held = TurnState::default();
        let mut used = None;
        let key = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert!(
            !held.event(Event::Key(key), &mut screen, &queue, &cancel, &mut used),
            "the turn still owes its events"
        );
        assert!(cancel.cancelled(), "the running request is stopped");
        assert!(held.interrupted, "and the cut reply is announced");
        assert!(held.ended, "Ctrl-D ends input, so the session ends after");
        // A line the turn had already taken into its history stays taken.
        held.queued.push(Pending {
            line: "hello".into(),
            turn: true,
        });
        assert!(!held.event(
            Event::User("hello".into()),
            &mut screen,
            &queue,
            &cancel,
            &mut used
        ));
        assert!(held.queued.is_empty(), "the read line is not handed back");
    }

    /// Two Esc presses behind a turn that had already finished: the whole
    /// answer is on screen, so no "partial reply" line and no lost notice.
    /// A line of nothing but spaces is no message: it never becomes a queue
    /// row or a `█` block.
    #[test]
    fn explore_takes_on_and_off() {
        assert!(matches!(parse_command("/explore"), Command::Explore(None)));
        assert!(matches!(
            parse_command("/explore on"),
            Command::Explore(Some(true))
        ));
        assert!(matches!(
            parse_command("/explore off"),
            Command::Explore(Some(false))
        ));
        assert!(matches!(
            parse_command("/explore sideways"),
            Command::Unknown(_)
        ));
        // Setting the side the session is already on changes nothing.
        let mut session = bare_session();
        session.set_mode(tools::Mode::Normal);
        let before = session.messages.all().len();
        let mut console = Console::Stdout;
        session.dispatch("/explore off", &mut console);
        assert!(!session.mode.explore());
        assert_eq!(session.messages.all().len(), before, "no note for a no-op");
        session.dispatch("/explore on", &mut console);
        assert!(session.mode.explore());
        session.dispatch("/explore off", &mut console);
        assert!(!session.mode.explore());
    }

    #[test]
    fn a_whitespace_line_is_not_submitted() {
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let mut screen = ui::Screen::test_screen(40, 12);
        screen.insert_text("   ");
        let mut held = TurnState::default();
        held.submit(&mut screen, &queue);
        assert!(held.queued.is_empty(), "a blank line takes no queue row");
        assert!(screen.is_empty(), "and the prompt is cleared");
    }

    /// A line Ctrl-C settled while a turn ran is a history step: the screen saw
    /// the key and holds it, since the turn has no session to write the file.
    #[test]
    fn a_line_ctrl_c_dropped_mid_turn_is_remembered() {
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let cancel = http::Cancel::new();
        let mut screen = ui::Screen::test_screen(60, 20);
        let mut held = TurnState::default();
        let mut used = None;
        screen.insert_text("half a thought");
        held.event(
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            &mut screen,
            &queue,
            &cancel,
            &mut used,
        );
        assert_eq!(
            screen.take_dropped(),
            vec!["half a thought".to_string()],
            "the line waits for the session that owns the state tree"
        );
        assert!(screen.take_dropped().is_empty(), "and only once");
        assert!(screen.is_empty(), "the prompt is clear");
    }

    /// A line Ctrl-C settled reaches the file, not only the walk: that is the
    /// whole fix, so the test reads `history.jsonl` back. A repeat of the
    /// newest is not a second step, as in the screen's walk.
    #[test]
    fn a_dropped_line_is_written_to_the_history_file() {
        state::testenv::home("ctrl-c-history", |home| {
            let cwd = home.join("work");
            std::fs::create_dir_all(&cwd).unwrap();
            let mut session = bare_session();
            session.state.cwd = cwd.clone();
            let mut screen = ui::Screen::test_screen(40, 10);
            screen.insert_text("settled by Ctrl-C");
            screen.apply_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
            session.keep_dropped(&mut screen);
            assert_eq!(
                state::read_history(&cwd),
                vec!["settled by Ctrl-C".to_string()],
                "the next start reads it back"
            );
            // The same line again: the file already ends with it.
            screen.insert_text("settled by Ctrl-C");
            screen.apply_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
            session.keep_dropped(&mut screen);
            assert_eq!(state::read_history(&cwd).len(), 1, "a repeat is not a step");
        });
    }

    #[test]
    fn a_cancel_after_a_finished_turn_is_no_interrupt() {
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let cancel = http::Cancel::new();
        let mut screen = ui::Screen::test_screen(60, 20);
        let mut held = TurnState::default();
        let mut used = None;
        let esc = || Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        held.event(esc(), &mut screen, &queue, &cancel, &mut used);
        held.event(esc(), &mut screen, &queue, &cancel, &mut used);
        assert!(held.interrupted);
        assert!(held.event(
            Event::Done(Ok(turn::Ended {
                measured: None,
                stopped: false,
            })),
            &mut screen,
            &queue,
            &cancel,
            &mut used
        ));
        assert!(!held.interrupted, "the answer was whole before the cancel");
    }

    #[test]
    fn a_failed_shell_command_keeps_its_words_and_loses_the_header() {
        let server = Server::new(Vec::new());
        let mut session = session_at(&server);
        let (_tx, rx) = events();
        let mut screen = ui::Screen::test_screen(60, 20);

        session.shell("exit 3", &mut screen, &rx);
        let rows = screen.transcript();
        assert!(
            rows.iter().any(|row| row.contains("▷ exit 3 ✗")),
            "{rows:?}"
        );
        assert!(!rows.iter().any(|row| row.contains("exit: 3")), "{rows:?}");
    }

    #[test]
    fn keys_and_work_share_the_prompt_while_a_command_runs() {
        let cancel = http::Cancel::new();
        let (tx, rx) = events();
        tx.send(down(KeyCode::Char('q'))).unwrap();
        tx.send(down(KeyCode::Char('p'))).unwrap();
        tx.send(Event::Paste("asted".into())).unwrap();
        tx.send(Event::Resize).unwrap();
        tx.send(down(KeyCode::Enter)).unwrap();
        tx.send(Event::Eof).unwrap();
        let mut screen = ui::Screen::test_screen(60, 20);

        let mut shown = Shown::default();
        let (joined, queued) = thread::scope(|scope| {
            let handle = scope.spawn(|| 7u32);
            pump(&mut screen, &rx, &cancel, handle, &mut shown, &mut false)
        });
        assert_eq!(joined, Some(7));
        assert_eq!(queued.as_deref(), Some("qpasted"), "the line is kept");
        assert!(!shown.explore, "no mode key was pressed");
        assert!(cancel.cancelled(), "the end of input cancels the work");
    }

    #[test]
    fn the_model_chooser_switches_to_the_row_enter_is_on() {
        let (tx, rx) = events();
        tx.send(down(KeyCode::Enter)).unwrap();
        let mut session = bare_session();
        session.providers[0].models.push(api::ModelInfo {
            id: "n".into(),
            context: Some(1),
        });
        let mut screen = ui::Screen::test_screen(60, 20);
        session.browse_models(&mut screen, &rx, "p/n", Scope::Dir);
        assert_eq!(session.model, "n");
        assert_eq!(screen.menu_selected(), 0, "the chooser closed");

        // A query that matches nothing is reported and then cleared.
        let (tx, rx) = events();
        tx.send(down(KeyCode::Enter)).unwrap();
        let mut screen = ui::Screen::test_screen(60, 20);
        session.browse_models(&mut screen, &rx, "nothing-matches", Scope::Dir);
        assert!(session.model == "n", "the earlier choice stands");
    }

    #[test]
    fn thinking_lists_levels_and_sets_one_without_a_chooser() {
        crate::state::testenv::home("main-levels", |home| {
            let cwd = home.join("work");
            std::fs::create_dir_all(&cwd).unwrap();
            let mut session = Session {
                state: state::State {
                    cwd: cwd.clone(),
                    ..state::State::default()
                },
                ..bare_session()
            };
            session.providers[0].cfg.thinking = vec![
                ("off".into(), json!({})),
                ("high".into(), json!({ "reasoning_effort": "high" })),
            ];
            let (_tx, rx) = std::sync::mpsc::channel();
            let mut screen = ui::Screen::test_screen(60, 20);
            let mut console = Console::Screen {
                screen: &mut screen,
                rx: &rx,
            };
            session.dispatch("/thinking", &mut console);
            session.dispatch("/thinking off", &mut console);
            assert_eq!(session.thinking.as_deref(), Some("off"));
            assert_eq!(
                session.state.thinking_for(&session.spec()).as_deref(),
                Some("off")
            );
            let rows = screen.transcript();
            assert!(
                rows.iter().any(|row| row.contains("Levels: off, high")),
                "{rows:?}"
            );

            // `-g` writes the default instead, and drops this directory's own
            // level: otherwise the default would never apply where it was set.
            let (_tx, rx) = std::sync::mpsc::channel();
            let mut screen = ui::Screen::test_screen(60, 20);
            session.choose_level(
                "high".into(),
                Scope::Global,
                &mut Console::Screen {
                    screen: &mut screen,
                    rx: &rx,
                },
            );
            let spec = session.spec();
            assert_eq!(
                state::load_default().thinking_for(&spec).as_deref(),
                Some("high")
            );
            assert_eq!(session.state.thinking_for(&spec), None, "the pin goes");
            assert_eq!(state::load(&cwd).thinking_for(&spec), None);

            // A switch to that model follows the default it just wrote: the
            // start and the switch resolve through the same rule.
            session.set_model(0, "m".into(), Scope::Dir);
            assert_eq!(session.thinking.as_deref(), Some("high"));

            // Each global write keeps the other key: the file holds both.
            session.set_model(0, "m".into(), Scope::Global);
            let defaults = state::load_default();
            assert_eq!(defaults.model.as_deref(), Some("p/m"));
            assert_eq!(defaults.thinking_for(&spec).as_deref(), Some("high"));
        });
    }

    #[test]
    fn bare_global_thinking_reports_the_effective_default() {
        crate::state::testenv::home("main-thinking-effective", |home| {
            let cwd = home.join("work");
            std::fs::create_dir_all(&cwd).unwrap();
            let mut session = Session {
                state: state::State {
                    cwd,
                    ..state::State::default()
                },
                ..bare_session()
            };
            session.shape = Some(catalog::Shape {
                mask: 1 << 4 | 1 << 5,
                toggle: false,
                default: Some("high".into()),
            });
            let spec = session.spec();
            let mut defaults = state::Defaults::default();
            defaults.set_thinking(&spec, "low");
            session.save_defaults(&defaults).unwrap();
            let (_tx, rx) = std::sync::mpsc::channel();
            let mut screen = ui::Screen::test_screen(80, 20);
            session.dispatch(
                "/thinking -g",
                &mut Console::Screen {
                    screen: &mut screen,
                    rx: &rx,
                },
            );
            let rows = screen.transcript();
            assert!(
                rows.iter().any(|row| row
                    .contains("Default thinking: high (a directory without one starts here")),
                "saved low clamps to the next available high: {rows:?}"
            );

            session.shape = Some(catalog::Shape {
                mask: 1 << 4 | 1 << 5,
                toggle: false,
                default: None,
            });
            let defaults = state::Defaults::default();
            session.save_defaults(&defaults).unwrap();
            let mut screen = ui::Screen::test_screen(80, 20);
            session.dispatch(
                "/thinking -g",
                &mut Console::Screen {
                    screen: &mut screen,
                    rx: &rx,
                },
            );
            let rows = screen.transcript();
            assert!(
                rows.iter().any(|row| row
                    .contains("Default thinking: high (a directory without one starts here")),
                "an unset saved level uses the catalog's clamped default: {rows:?}"
            );
        });
    }

    /// Leaving a session for another closes it like `/new`: the title it never
    /// got falls back to its first request.
    #[test]
    fn a_resume_closes_the_session_it_leaves() {
        let _guard = crate::tools::TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        crate::state::testenv::home("main-resume-finalize", |home| {
            let cwd = home.join("work");
            std::fs::create_dir_all(&cwd).unwrap();
            let dir = sessions::dir(&cwd).unwrap();
            stored_session(&dir, "abc123", "the other", "earlier words");
            let mut session = bare_session();
            session.state.cwd = cwd.clone();
            session.store = Some(Store::fresh(dir.clone(), "aaa111"));
            session.record(json!({ "role": "user", "content": "the left one" }));
            session.resume("abc123", None).unwrap();
            let left = sessions::Meta::load(&dir, "aaa111").unwrap();
            assert_eq!(left.title, "the left one");
        });
    }

    /// A session switch stops the title request the old session left in
    /// flight: its answer would name a session that is over. `/new` and a
    /// resume are both that boundary.
    #[test]
    fn a_session_switch_cancels_the_title_request_it_leaves() {
        let _guard = crate::tools::TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        crate::state::testenv::home("main-naming-cancel", |home| {
            let cwd = home.join("work");
            std::fs::create_dir_all(&cwd).unwrap();
            let dir = sessions::dir(&cwd).unwrap();
            stored_session(&dir, "abc123", "the other", "earlier words");
            let mut session = bare_session();
            session.state.cwd = cwd.clone();
            session.store = Some(Store::fresh(dir.clone(), "aaa111"));
            let (_tx, rx) = mpsc::channel::<Option<(String, String)>>();
            let cancel = Arc::new(http::Cancel::new());
            session.naming = Some(Naming {
                rx,
                cancel: Arc::clone(&cancel),
            });
            session.new_session(None);
            assert!(session.naming.is_none(), "the wait ended");
            assert!(cancel.cancelled(), "the request was not stopped");
            let (_tx, rx) = mpsc::channel::<Option<(String, String)>>();
            let cancel = Arc::new(http::Cancel::new());
            session.naming = Some(Naming {
                rx,
                cancel: Arc::clone(&cancel),
            });
            session.resume("abc123", None).unwrap();
            assert!(session.naming.is_none(), "the wait ended");
            assert!(cancel.cancelled(), "the request was not stopped");
        });
    }

    /// A session switch kills the background tasks the old session left
    /// running, and forgets their ids: a task dies with the session that
    /// started it, and `/new` and a resume are both that boundary.
    #[test]
    fn a_session_switch_kills_the_tasks_the_old_one_left() {
        let _guard = crate::tools::TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        crate::state::testenv::home("main-bg-boundary", |home| {
            let cwd = home.join("work");
            std::fs::create_dir_all(&cwd).unwrap();
            let dir = sessions::dir(&cwd).unwrap();
            stored_session(&dir, "abc123", "the other", "earlier words");
            let mut session = bare_session();
            session.state.cwd = cwd.clone();
            session.store = Some(Store::fresh(dir.clone(), "aaa111"));
            let start = || {
                let out = tools::execute(
                    "bg",
                    &json!({ "action": "start", "command": "sleep 30" }).to_string(),
                    &http::Cancel::new(),
                    tools::Mode::Normal,
                );
                out.strip_prefix("task ")
                    .and_then(|rest| rest.split(':').next())
                    .and_then(|id| id.parse::<u64>().ok())
                    .unwrap_or_else(|| panic!("{out}"))
            };
            let check = |id: u64| {
                tools::execute(
                    "bg",
                    &json!({ "action": "check", "id": id }).to_string(),
                    &http::Cancel::new(),
                    tools::Mode::Normal,
                )
            };
            let id = start();
            session.new_session(None);
            let out = check(id);
            assert!(out.contains(&format!("no task {id}")), "{out}");
            let id = start();
            session.resume("abc123", None).unwrap();
            let out = check(id);
            assert!(out.contains(&format!("no task {id}")), "{out}");
        });
    }

    /// The body field a provider routes its cache by follows the session id,
    /// like the header does.
    #[test]
    fn a_new_session_carries_its_id_in_the_body_field_too() {
        let _guard = crate::tools::TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut session = bare_session();
        session.providers[0].cfg.session_field = Some("prompt_cache_key".into());
        session.new_session(None);
        assert_eq!(
            session.providers[0].fields["prompt_cache_key"],
            json!(session.sid)
        );
    }

    #[test]
    fn the_session_chooser_resumes_what_it_is_on_and_closes_on_esc() {
        crate::state::testenv::home("main-browse-sessions", |home| {
            let cwd = home.join("work");
            std::fs::create_dir_all(&cwd).unwrap();
            let dir = sessions::dir(&cwd).unwrap();
            stored_session(&dir, "abc123", "the one", "earlier words");

            // Esc closes the chooser and leaves its rows in the transcript.
            let (tx, rx) = events();
            tx.send(down(KeyCode::Esc)).unwrap();
            let mut session = bare_session();
            session.state.cwd = cwd.clone();
            session.store = Some(Store::fresh(dir.clone(), "aaa111"));
            let mut screen = ui::Screen::test_screen(60, 20);
            session.browse_sessions(&mut screen, &rx, "");
            assert!(
                session.store.as_ref().unwrap().meta.is_none(),
                "nothing resumed"
            );

            // Enter resumes the selected session: its history replaces the
            // live one, and the screen replays it.
            let (tx, rx) = events();
            tx.send(down(KeyCode::Enter)).unwrap();
            let mut screen = ui::Screen::test_screen(60, 40);
            session.browse_sessions(&mut screen, &rx, "");
            assert_eq!(session.sid, "abc123");
            assert!(session
                .messages
                .all()
                .iter()
                .any(|m| m["content"] == "earlier words"));
            let rows = screen.transcript();
            assert!(rows.iter().any(|row| row.contains("Resumed")), "{rows:?}");
            assert!(
                rows.iter().any(|row| row.contains("earlier words")),
                "{rows:?}"
            );

            // A directory with no sessions says so.
            let mut session = bare_session();
            session.state.cwd = home.join("empty");
            std::fs::create_dir_all(home.join("empty")).unwrap();
            let mut screen = ui::Screen::test_screen(60, 20);
            session.browse_sessions(&mut screen, &rx, "");
            let rows = screen.transcript();
            assert!(
                rows.iter().any(|row| row.contains("no sessions")),
                "{rows:?}"
            );

            // And no working directory at all is its own answer.
            let mut session = bare_session();
            session.browse_sessions(&mut screen, &rx, "");
            let rows = screen.transcript();
            assert!(
                rows.iter().any(|row| row.contains("working directory")),
                "{rows:?}"
            );
        });
    }

    /// Delete in `/sessions` takes the row it stands on off disk and out of
    /// the list, refuses the session that is running, and the chooser goes on
    /// listing what is left.
    #[test]
    fn deleting_removes_the_row_it_stands_on_and_refuses_the_live_session() {
        crate::state::testenv::home("main-browse-delete", |home| {
            let cwd = home.join("work");
            std::fs::create_dir_all(&cwd).unwrap();
            let dir = sessions::dir(&cwd).unwrap();
            // Rows come newest id first: bbb222 is the one a Delete lands on.
            stored_session(&dir, "aaa111", "the live one", "shared needle");
            stored_session(&dir, "bbb222", "the other one", "shared needle");
            let (tx, rx) = events();
            tx.send(down(KeyCode::Delete)).unwrap();
            tx.send(down(KeyCode::Delete)).unwrap();
            tx.send(down(KeyCode::Esc)).unwrap();
            let mut session = bare_session();
            session.sid = "aaa111".into();
            session.state.cwd = cwd.clone();
            session.store = Some(Store::fresh(dir.clone(), "aaa111"));
            let mut screen = ui::Screen::test_screen(80, 24);
            session.browse_sessions(&mut screen, &rx, "");
            let rows = screen.transcript();
            assert!(
                rows.iter().any(|row| row.contains("Deleted bbb222")),
                "{rows:?}"
            );
            assert!(
                rows.iter()
                    .any(|row| row.contains("the live session cannot be deleted")),
                "{rows:?}"
            );
            // The deleted one is off disk and out of the listing; the live one
            // is still what it was.
            let left: Vec<String> = sessions::list(&cwd).into_iter().map(|m| m.id).collect();
            assert_eq!(left, vec!["aaa111".to_string()]);
            assert!(!dir.join("bbb222.jsonl").exists());
            assert!(!dir.join("bbb222.json").exists());
            assert!(!screen.menu_open(), "Esc closed the chooser");
        });
    }

    #[test]
    fn a_piped_listing_numbers_what_it_shows_and_resumes_by_number() {
        crate::state::testenv::home("main-list-piped", |home| {
            let cwd = home.join("work");
            std::fs::create_dir_all(&cwd).unwrap();
            let dir = sessions::dir(&cwd).unwrap();
            stored_session(&dir, "abc123", "the first", "a needle");
            let mut session = bare_session();
            session.state.cwd = cwd.clone();
            session.store = Some(Store::fresh(dir.clone(), "aaa111"));

            session.list_piped("");
            assert_eq!(session.picks, vec!["abc123".to_string()]);
            session.list_piped("needle");
            assert_eq!(session.picks, vec!["abc123".to_string()]);
            session.list_piped("nothing");
            assert!(session.picks.is_empty(), "a search replaces the list");
            session.list_piped("");
            session.list_piped("1");
            assert_eq!(session.sid, "abc123", "the number resumes the row");
            assert!(session
                .messages
                .all()
                .iter()
                .any(|m| m["content"] == "a needle"));

            // A number that was never listed, and a directory with nothing in
            // it, are both answered rather than fatal.
            session.list_piped("9");
            let mut empty = bare_session();
            empty.state.cwd = home.join("empty");
            std::fs::create_dir_all(home.join("empty")).unwrap();
            empty.list_piped("");
            empty.list_piped("7");
            // No working directory: nothing to list at all.
            let mut bare = bare_session();
            bare.list_piped("");
        });
    }

    #[test]
    fn a_new_session_keeps_the_store_and_takes_a_new_id() {
        let _guard = crate::tools::TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let dir = crate::state::testenv::dir("main-new");
        let mut session = bare_session();
        session.store = Some(Store::fresh(dir.clone(), "abc123"));
        session.sid = "abc123".into();
        session.providers[0].cfg.session_header = Some("x-session".into());
        session.providers[0]
            .headers
            .push(("x-session".into(), "abc123".into()));
        session.record(json!({ "role": "user", "content": "hi" }));
        let mut screen = ui::Screen::test_screen(60, 20);

        session.new_session(Some(&mut screen));
        assert_ne!(session.sid, "abc123");
        assert_eq!(
            session.messages.all().len(),
            2,
            "the base, and nothing else"
        );
        assert!(session.messages.all()[0]["role"] == "system");
        assert_eq!(
            session.providers[0].headers[0],
            ("x-session".to_string(), session.sid.clone()),
            "the provider token follows the conversation"
        );
        assert_eq!(session.store.as_ref().unwrap().dir, dir, "same directory");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
