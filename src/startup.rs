//! The process bootstrap: config, providers, instructions and skills, the
//! splash, and the session the first line runs. Also what the interface says
//! about the model a session is on: the selection is made here, and the info
//! row and the choosers report it for the session's life.

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use ratatui::crossterm::terminal;
use serde_json::{json, Value};

use crate::api;
use crate::config;
use crate::http;
use crate::mcp;
use crate::prompt::system_with_instructions;
use crate::render::Paint;
use crate::repl::{self, choose, narrow, Chooser, Event};
use crate::sandbox;
use crate::sessions;
use crate::skills;
use crate::state;
use crate::store::{Messages, Store};
use crate::text::{plural, strip_control};
use crate::tools;
use crate::ui;
use crate::web;

use super::{Provider, Session};

pub(crate) fn run(start: Option<tools::Mode>, options: &super::Options) -> Result<(), String> {
    // A one-shot (`--prompt`) is a pipe's run whether or not a terminal is
    // attached: stdout is the answer, so nothing of the session's own — the
    // splash, the notices, the first start's questions — may reach it.
    let interactive = ui::is_interactive() && options.prompt.is_none();
    // What a terminal's start says is kept for the session's transcript: the
    // screen can come up only once nothing is left to ask on stdin, and lines
    // written before it would go with the alternate screen.
    let mut log = interactive.then(StartLog::default);
    // No file yet: a terminal asks which providers to write; a pipe gets the
    // example file and the line that says to edit it.
    if let Some(line) = config::unkept() {
        warn(&mut log, line);
    }
    let setup = config::path().is_some_and(|p| !p.exists()) && interactive;
    if setup {
        first_run(log.as_mut().expect("a first start is interactive"))?;
    }
    let cfg = config::load()?;
    // A key the file carries that axe does not define is ignored, and said out
    // loud once: a typo that silently changed nothing would read as working.
    for line in &cfg.unknown {
        warn(&mut log, &format!("config: {line}"));
    }
    // `web_search` holds its token rather than the config: read once, like the
    // providers, and never re-read mid-session.
    web::set_brave_key(cfg.search.brave_key.clone());
    // Confinement is announced before anything runs, once, next to the
    // provider lines: weaker than promised must never be silent — for the user
    // hearing it now or the model reading the history it joins.
    sandbox::set_commands(cfg.explore_commands.clone());
    let sandbox_note = sandbox::init();
    if let Some(note) = &sandbox_note {
        warn(&mut log, note);
    }
    super::note_sandbox(sandbox_note.clone());
    if let Some(line) = state::unkept() {
        warn(&mut log, line);
    }
    // Instructions are read once at startup, before any request: the system
    // prompt is a stable prefix and must not change mid-session.
    // Order: config `agents`, then the project's AGENTS.md, then `system`.
    let mut agents_warnings = Vec::new();
    let global_agents = cfg
        .agents
        .as_deref()
        .and_then(|file| config::read_agents(file, &mut agents_warnings));
    // The working directory identifies this directory's state file and anchors
    // the project's AGENTS.md; read it once.
    let cwd = std::env::current_dir().ok();
    let state = match &cwd {
        Some(dir) => state::load(dir),
        None => state::State::default(),
    };
    let project_file = cwd
        .as_deref()
        .and_then(config::find_agents)
        .filter(|f| Some(f.as_path()) != cfg.agents.as_deref());
    let project_agents = project_file
        .as_deref()
        .and_then(|file| config::read_agents(file, &mut agents_warnings));
    for line in &agents_warnings {
        warn(&mut log, line);
    }

    // Skills are read once, like the instructions: the catalogue is part of
    // the stable prefix.
    let loaded_skills = skills::load(cwd.as_deref(), &cfg.skills);
    // Explore mode's second writable directory, and the only one that outlives
    // the session: scratch is removed at exit, so a plan needs its own place.
    // `--no-session` keeps nothing under the state tree, this directory
    // included: a child session leaves no trace of its own.
    if !options.no_session {
        if let Some(project) = cwd.as_deref().and_then(state::project) {
            let plan = project.join("plan");
            match state::private_dir(&plan) {
                Ok(()) => sandbox::set_plan(&plan),
                Err(e) => warn(&mut log, &format!("plan directory: {e}")),
            }
        }
    }
    for warning in &loaded_skills.warnings {
        warn(&mut log, warning);
    }
    let project_skills = loaded_skills
        .skills
        .iter()
        .filter(|skill| skill.scope == skills::Scope::Project)
        .count();
    // Named once, next to the splash: which instructions and skills are in
    // force is part of the session's identity, not a warning.
    let mut notices = Vec::new();
    // Only a human at a terminal reads the splash; a child session's piped
    // trace has no use for a line about its own flag.
    if options.no_session && log.is_some() {
        notices.push("--no-session: nothing is kept under the state tree".to_string());
    }
    if let Some(file) = project_file.as_deref().filter(|_| project_agents.is_some()) {
        notices.push(format!(
            "Using project instructions from {}",
            file.display()
        ));
    }
    if project_skills > 0 {
        notices.push(format!(
            "Using {project_skills} project skill{}",
            plural(project_skills)
        ));
    }
    // The mode is history, not prompt: `--unsafe` decides where a session
    // starts, then the config, and the note below tells the model which side
    // it is on. A flag decides only this start: `/new` brings explore mode
    // back like it does for a directory that starts read-only.
    let mode = start.unwrap_or(if cfg.explore_by_default {
        tools::Mode::Explore
    } else {
        tools::Mode::Normal
    });
    // The directory's sessions, read before the banner so a directory with no
    // sessions gets the line that says where to start. Old bodies are
    // compressed first, on this thread and before any screen is up: a
    // background archiver would race a session resumed from the chooser (its
    // sidecar and body write under the archiver) and warn under a live screen.
    let mut startup = Vec::new();
    if let Some(dir) = &cwd {
        if !options.no_session {
            sessions::archive_old(dir, sessions::KEEP);
            let (metas, skipped) = sessions::list_checked(dir);
            for line in skipped {
                warn(&mut log, &line);
            }
            startup = metas;
            startup.truncate(15);
        }
    }
    if startup.is_empty() {
        notices.push(first_run_note(mode).to_string());
    }
    // The splash comes before the first provider is asked for anything: it
    // needs nothing from one, and a provider that is slow or silent must not
    // leave the terminal blank. A piped run prints neither the splash, the
    // selection nor these notices: stdout is the transcript, and nobody asked
    // who is answering.
    if let Some(log) = log.as_mut() {
        banner(log, &notices);
    }
    let sid = session_id();
    let asks = asking(&cfg.providers, &sid)?;
    let (global, broken_default) = state::load_default_noted();
    if let Some(line) = broken_default {
        warn(&mut log, &line);
    }
    // The directory's own choice wins, then the state root's default, then the
    // config's `model`, which is the seed for a machine that has picked none.
    // `-m` is above them all: an `agent` call hands its child the model this
    // session is on, whatever this directory remembers.
    let picks = [
        options.model.as_deref().or(state.model.as_deref()),
        global.model.as_deref(),
        cfg.model.as_deref(),
    ];
    let (providers, joining) = gather(asks, &sid, picks, &mut log);
    if providers.is_empty() {
        return Err("no models available".into());
    }
    let (provider, model) = resolve(&providers, picks, &mut log);
    // Thinking level follows the model: it is remembered per `provider/id`,
    // first for this directory, then for the state root's default, then for the
    // config. A provider with no `thinking` table of its own falls back to the
    // embedded catalog for its ladder, and a model id the catalog hosts
    // disagree on asks once (or uses the union when nobody can ask).
    let spec = format!("{}/{}", providers[provider].name, model);
    let (shape, conflicts) = if providers[provider].cfg.thinking.is_empty() {
        match crate::catalog::resolve(
            &providers[provider].cfg,
            &model,
            global.shape_for(&spec).as_ref(),
        ) {
            crate::catalog::Resolution::Shape(shape) => (Some(shape), Vec::new()),
            crate::catalog::Resolution::Conflict(shapes) => {
                let union = crate::catalog::union(&shapes);
                (Some(union), shapes)
            }
            crate::catalog::Resolution::None => (None, Vec::new()),
        }
    } else {
        (None, Vec::new())
    };
    // `--thinking` is above them all: an `agent` call hands its child the level
    // this session is on, whatever a directory of its own remembers.
    let chosen = options
        .thinking
        .clone()
        .or_else(|| level_of(&state, &global, &cfg.thinking, &spec));
    let thinking = settle_level(&providers[provider].cfg, shape.as_ref(), chosen);
    validate_level(
        &providers[provider].cfg,
        shape.as_ref(),
        thinking.as_deref(),
        &mut log,
    );

    // Built once. The mode lives in the history, not here, so a toggle leaves
    // the prefix byte-identical and the provider's cache intact. The project's
    // file is tagged: it is data about the repository, not authority.
    let skills_section = skills::prompt_section(&loaded_skills.skills);
    let system = system_with_instructions(
        global_agents.as_deref(),
        project_agents.as_deref().zip(project_file.as_deref()),
        cfg.system.as_deref(),
        Some(skills_section.as_str()).filter(|text| !text.is_empty()),
    );
    // MCP servers are read once, like the instructions: their tools join the
    // tool catalogue, and the catalogue is part of the request's cached prefix.
    // A project's file is code the repository shipped, so it runs only after
    // one approval; the prompt here is the only question a start asks.
    let notices = mcp::start(cwd.as_deref(), interactive, mode.explore());
    if let Some(log) = log.as_mut() {
        if let Some(row) = mcp_row(&mcp::standing()) {
            log.spans(row);
        }
    }
    for line in notices {
        match log.as_mut() {
            Some(log) => log.say(Paint::Plain, &strip_control(&line)),
            None => crate::text::warn(&line),
        }
    }
    let messages = Messages::new(
        json!({ "role": "system", "content": system }),
        mode,
        sandbox_note.as_deref(),
    );

    let store = if options.no_session {
        None
    } else {
        cwd.as_deref()
            .and_then(sessions::dir)
            .map(|dir| Store::fresh(dir, &sid))
    };
    // An `agent` call hands its child this session's model and thinking level
    // unless it names either, and a tool sees no session: the selection is kept
    // where it reads.
    tools::set_agent_model(Some(spec.clone()));
    tools::set_agent_thinking(thinking.clone());

    let session = Session {
        one: options.prompt.clone(),
        state,
        no_session: options.no_session,
        ended: false,
        compact_failed: None,
        providers,
        provider,
        model,
        thinking,
        shape,
        conflicts,
        mode,
        used: None,
        cached: 0,
        cache_write: 0,
        used_bytes: 0,
        speed: None,
        messages,
        sid,
        store,
        startup,
        picks: Vec::new(),
        naming: None,
        warning: None,
        skills: loaded_skills.skills,
        cfg_thinking: cfg.thinking,
        notify: cfg.notify,
        setup,
        joining: Some(joining).filter(|j| !j.done()),
    };

    // `--prompt` is a one-shot request, so the REPL never starts: not on a
    // terminal either. It is what an `agent` call hands its child, and what a
    // user can ask of a pipe.
    if interactive {
        session.run_interactive(log.unwrap_or_default())
    } else {
        session.run_piped()
    }
}

/// The levels a model offers: the config's own table when it has one, else the
/// catalog shape, else the historical single synthetic `off`.
pub(crate) fn level_names(
    provider: &config::ProviderConfig,
    shape: Option<&crate::catalog::Shape>,
) -> Vec<String> {
    if !provider.thinking.is_empty() {
        return provider.thinking.iter().map(|(k, _)| k.clone()).collect();
    }
    if let Some(shape) = shape {
        let names = shape.levels();
        if !names.is_empty() {
            return names;
        }
    }
    vec!["off".to_string()]
}

/// The request fields a level adds: the config's table wins over the catalog,
/// whose levels spell themselves through one generic rule.
pub(crate) fn thinking_body(
    provider: &config::ProviderConfig,
    shape: Option<&crate::catalog::Shape>,
    level: Option<&str>,
) -> Option<Value> {
    if !provider.thinking.is_empty() {
        return provider.thinking_body(level);
    }
    shape.and_then(|shape| shape.body(level?))
}

/// Settle a chosen level against the model: a catalog shape clamps a level it
/// does not name (or picks the model's default when none was chosen); a
/// config table keeps its old meaning, where unset is the provider default.
pub(crate) fn settle_level(
    provider: &config::ProviderConfig,
    shape: Option<&crate::catalog::Shape>,
    chosen: Option<String>,
) -> Option<String> {
    if !provider.thinking.is_empty() {
        return chosen;
    }
    let shape = shape?;
    match chosen {
        Some(level) if shape.has(&level) => Some(level),
        Some(level) => crate::catalog::clamp(&shape.levels(), &level).or(Some(level)),
        None => shape.default_level(),
    }
}

/// Map user input onto a configured level name. Returns the canonical name, so
/// the config never stores an alias.
pub(crate) fn set_thinking(
    provider: &config::ProviderConfig,
    shape: Option<&crate::catalog::Shape>,
    input: &str,
) -> Result<String, String> {
    let names = level_names(provider, shape);
    names
        .iter()
        .find(|name| name.eq_ignore_ascii_case(input))
        .cloned()
        .ok_or_else(|| {
            format!(
                "unknown thinking level: {input} (known: {})",
                names.join(", ")
            )
        })
}

/// The thinking level a `provider/id` starts on: this directory's own, then the
/// state root's default, then the config's. One answer for both the start and a
/// mid-session switch, so a default never applies in one and not the other.
pub(crate) fn level_of(
    state: &state::State,
    global: &state::Defaults,
    cfg: &[(String, String)],
    spec: &str,
) -> Option<String> {
    state.thinking_for(spec).or_else(|| {
        global.thinking_for(spec).or_else(|| {
            cfg.iter()
                .find(|(s, _)| s == spec)
                .map(|(_, level)| level.clone())
        })
    })
}

/// Warn once at startup if the config remembers a level the provider dropped.
pub(crate) fn validate_level(
    provider: &config::ProviderConfig,
    shape: Option<&crate::catalog::Shape>,
    level: Option<&str>,
    log: &mut Option<StartLog>,
) {
    let Some(level) = level else { return };
    if shape.is_some() && provider.thinking.is_empty() {
        return;
    }
    if !level_names(provider, shape)
        .iter()
        .any(|name| name == level)
    {
        warn(
            log,
            &format!(
                "{}: thinking level \"{level}\" is not configured, using default",
                provider.name
            ),
        );
    }
}

/// `provider/model`, the pair that answers a turn.
pub(crate) fn place(providers: &[Provider], provider: usize, model: &str) -> String {
    format!("{}/{}", providers[provider].name, model)
}

/// The directory a session runs in, as the info row says it: the home
/// directory is written `~`, which is the one part of the path that never has
/// to be read twice.
pub(crate) fn dir_label(cwd: &std::path::Path) -> String {
    let text = cwd.display().to_string();
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_default();
    let home = home.display().to_string();
    if home.is_empty() || !text.starts_with(&home) {
        return text;
    }
    match &text[home.len()..] {
        "" => "~".to_string(),
        // At a boundary: `/home/anonette` is not under `/home/anon`.
        rest if rest.starts_with('/') => format!("~{rest}"),
        _ => text,
    }
}

pub(crate) fn level(thinking: &Option<String>) -> String {
    thinking.clone().unwrap_or_else(|| "default".to_string())
}

/// The window as a whole percent, saturating: a count that overshoots the
/// window is full, not 140%.
pub(crate) fn fullness(used: u64, ctx: u64) -> u8 {
    (used.saturating_mul(100) / ctx.max(1)).min(100) as u8
}

/// Token counts in three characters where possible: `812`, `34k`, `1.0M`.
pub(crate) fn scaled(n: u64) -> String {
    match n {
        0..=9_999 => n.to_string(),
        10_000..=999_999 => format!("{}k", n / 1_000),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

/// Whole percent, with `<1%` for a history that is started but rounds to zero:
/// true on a million-token window, and `0%` would read as empty. The product is
/// taken in `u128` because both ends are the provider's numbers.
pub(crate) fn percent(used: u64, ctx: u64) -> String {
    let ctx = u128::from(ctx.max(1));
    match u128::from(used) * 100 / ctx {
        0 if used > 0 => "<1%".to_string(),
        n => format!("{n}%"),
    }
}

/// Splash, printed once above the live region: block letters for `axe`. It
/// lands in the transcript and is never repainted, so it must be narrower than
/// the terminal's margin-to-margin width on a narrow window.
pub(crate) const LOGO: &[&str] = &[" ▄▄▄  ▄▄ ▄▄ ▄▄▄▄▄", "██▀██ ▀█▄█▀ ██▄▄", "██▀██ ██ ██ ██▄▄▄"];

/// What `/sessions` says where this directory has none, with a terminal and
/// without one: a session is what the first request starts, and the empty list
/// is the only place that has to say so.
pub(crate) const NO_SESSIONS: &str =
    "no sessions in this directory\n  one begins with the first request; /new starts another\n";

/// The one line a directory with no sessions gets. The box's colour and the
/// `read-only` piece say what the mode is; neither says where to start, and the
/// keys that open the rest of the interface are named nowhere else on screen. A
/// directory with sessions to resume gets the chooser instead, whose header
/// carries its own keys.
pub(crate) fn first_run_note(mode: tools::Mode) -> &'static str {
    if mode.explore() {
        "read-only: /explore to write · /help · ↑ history · Tab completes"
    } else {
        "/help · ↑ history · Tab completes"
    }
}

/// What a start says before the session's screen is up: the logo and its
/// notices, the providers as they answer, the MCP servers, and the first
/// start's own answers. The screen cannot be up while the start is still
/// asking on stdin — the first start's questions, an MCP file's approval — so
/// these lines wait here and become the transcript's first block. A pipe has
/// no screen to hold them: its warnings go to stderr as they happen, and a
/// pipe is told nothing else.
#[derive(Default)]
pub(crate) struct StartLog(Vec<Vec<(Paint, String)>>);

impl StartLog {
    /// One line of styled spans.
    fn spans(&mut self, spans: Vec<(Paint, String)>) {
        self.0.push(spans);
    }

    /// `text` in one paint, one line per line: the newline that ends it ends
    /// the last line rather than a blank one after it.
    fn say(&mut self, paint: Paint, text: &str) {
        for line in ui::split(text) {
            self.spans(vec![(paint, line.to_string())]);
        }
    }

    /// A blank row: the logo and the notes under it are one block, not two.
    fn blank(&mut self) {
        self.0.push(Vec::new());
    }

    /// The lines as the screen takes them.
    pub(crate) fn lines(self) -> Vec<ratatui::text::Line<'static>> {
        self.0
            .iter()
            .map(|spans| crate::render::line_of(spans))
            .collect()
    }
}

/// A warning the start raises: into the transcript when a terminal is there to
/// hold it, and on stderr for a pipe.
fn warn(log: &mut Option<StartLog>, text: &str) {
    match log {
        Some(log) => log.say(
            Paint::Red,
            &format!("axe: {}", crate::text::terminal_safe(text)),
        ),
        None => crate::text::warn(text),
    }
}

/// The splash, as the transcript's first block: the logo with the release on
/// its second row, and the notices the start came up with under it.
pub(crate) fn banner(log: &mut StartLog, notes: &[String]) {
    let width = terminal::size().map(|(width, _)| width).unwrap_or(0);
    let logo_width = LOGO
        .iter()
        .map(|line| line.chars().count() as u16)
        .max()
        .unwrap_or(0);
    // The block logo must fit between the margins; a narrow terminal gets the
    // one-word mark instead of a wrapped banner.
    let logo: &[&str] = if width == 0 || width > logo_width {
        LOGO
    } else {
        &["axe"]
    };
    // The release rides the mark's second row; the one-word fallback has no
    // second row, so it takes the one it has.
    let version_row = (logo.len() - 1).min(1);
    for (i, line) in logo.iter().enumerate() {
        let mut spans = vec![(Paint::Cyan, line.to_string())];
        if i == version_row {
            spans.push((Paint::Dim, format!("   {}", env!("CARGO_PKG_VERSION"))));
        }
        log.spans(spans);
    }
    if !notes.is_empty() {
        log.blank();
        for note in notes {
            log.say(Paint::Dim, note);
        }
    }
}

/// The servers as one row under the providers': a loaded one with its tool
/// count, one waiting for `/mcp load` dimmed, one that failed red (its reason
/// is a notice of its own). `None` when nothing is configured.
fn mcp_row(servers: &[(String, mcp::Standing)]) -> Option<Vec<(Paint, String)>> {
    if servers.is_empty() {
        return None;
    }
    let mut spans = vec![(Paint::Dim, "mcp: ".to_string())];
    for (at, (name, standing)) in servers.iter().enumerate() {
        if at > 0 {
            spans.push((Paint::Plain, "  ".to_string()));
        }
        spans.push(match standing {
            mcp::Standing::Loaded(tools) => (Paint::Plain, format!("{name} {tools}")),
            mcp::Standing::NotLoaded => (Paint::Dim, name.clone()),
            mcp::Standing::Failed => (Paint::Red, name.clone()),
        });
    }
    Some(spans)
}

pub(crate) fn session_id() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut bytes).is_ok() {
            return bytes.iter().map(|b| format!("{b:02x}")).collect();
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}{:x}", std::process::id(), nanos)
}

pub(crate) fn models(providers: &[Provider]) -> String {
    let mut text = String::new();
    for p in providers {
        text.push_str(&format!("{}:\n", p.name));
        for m in &p.models {
            match m.context {
                Some(ctx) => text.push_str(&format!(
                    "  {}/{}  ({} context)\n",
                    p.name,
                    m.id,
                    scaled(ctx)
                )),
                None => text.push_str(&format!("  {}/{}\n", p.name, m.id)),
            }
        }
    }
    text
}

pub(crate) fn find(providers: &[Provider], spec: &str) -> Option<(usize, String)> {
    if let Some((pname, mid)) = spec.split_once('/') {
        if let Some(pi) = providers.iter().position(|p| p.name == pname) {
            if providers[pi].models.iter().any(|m| m.id == mid) {
                return Some((pi, mid.to_string()));
            }
        }
    }
    for (pi, p) in providers.iter().enumerate() {
        if p.models.iter().any(|m| m.id == spec) {
            return Some((pi, spec.to_string()));
        }
    }
    None
}

/// The first configured choice a provider actually offers: the directory's
/// pin, then the state root's default, then the config's seed. A choice that
/// names nothing is reported and passed over — a pin for a model that went
/// away must not keep a directory off its default — and with none left, the
/// first model of the first provider.
/// One provider's model list, with everything the request needs: the fan-out
/// runs it on a thread of its own, so nothing is resolved while it waits.
struct Ask {
    cfg: config::ProviderConfig,
    ep: http::Endpoint,
    key: Option<String>,
    headers: Vec<(String, String)>,
    models_ep: http::Endpoint,
    models_path: &'static str,
    /// The provider is not asked at all: its key is named but unset.
    skipped: Option<String>,
}

/// What one provider said.
enum Answer {
    Models(Vec<api::ModelInfo>),
    Skipped(String),
    Failed(String),
}

impl Ask {
    fn answer(&self) -> Answer {
        if let Some(why) = &self.skipped {
            return Answer::Skipped(why.clone());
        }
        match api::list_models(
            &self.models_ep,
            self.models_path,
            self.key.as_deref(),
            &self.headers,
        ) {
            Ok(models) => Answer::Models(models),
            Err(e) => Answer::Failed(e),
        }
    }
}

/// The asks, one per configured provider. Every URL is parsed here, on the
/// calling thread: a bad one is a config error and ends the run, not a thread
/// that fails quietly.
fn asking(providers: &[config::ProviderConfig], sid: &str) -> Result<Vec<Ask>, String> {
    let mut asks = Vec::with_capacity(providers.len());
    for pc in providers {
        let ep = http::parse_url(&pc.base_url).map_err(|e| format!("{}: {e}", pc.name))?;
        let key = pc.resolved_key();
        let mut headers = Vec::new();
        if let Some(name) = &pc.session_header {
            headers.push((name.clone(), sid.to_string()));
        }
        let (models_ep, models_path) = match &pc.models_url {
            Some(url) => {
                let ep = http::parse_url(url).map_err(|e| format!("{}: {e}", pc.name))?;
                let path = if ep.prefix.is_empty() { "/models" } else { "" };
                (ep, path)
            }
            None => (ep.clone(), "/models"),
        };
        let skipped = match (&key, &pc.api_key_env) {
            (None, Some(var)) => Some(format!("{var} is not set, skipping")),
            _ => None,
        };
        asks.push(Ask {
            cfg: pc.clone(),
            ep,
            key,
            headers,
            models_ep,
            models_path,
            skipped,
        });
    }
    Ok(asks)
}

/// One provider asked for its models, built as the session holds it: what
/// setup checks before it saves, and what a session adds once it has.
pub(crate) fn connect(pc: &config::ProviderConfig, sid: &str) -> Result<Provider, String> {
    let ask = asking(std::slice::from_ref(pc), sid)?.remove(0);
    if ask.skipped.is_some() {
        let var = pc.api_key_env.as_deref().unwrap_or_default();
        return Err(format!("${var} is not set"));
    }
    let answer = ask.answer();
    landed(ask, answer, sid)
}

/// How long a start waits for the provider its choice names once another one
/// has answered: an unreachable host must not hold the prompt back until its
/// connect gives up.
const CHOICE_WAIT: Duration = Duration::from_secs(5);

/// One provider's answer as it lands: its place in the config, its name, and
/// the provider or the line that says why it is not there.
type Landed = (usize, String, Result<Provider, String>);

/// Ask every provider at once and take answers as they land, one line each.
/// The start waits for the first that answers, then for the one the choice
/// names, at most `CHOICE_WAIT` longer; whoever is still being asked joins the
/// session later through `Joining`. The providers come back in config order.
fn gather(
    asks: Vec<Ask>,
    sid: &str,
    picks: [Option<&str>; 3],
    log: &mut Option<StartLog>,
) -> (Vec<Provider>, Joining) {
    let asked: Vec<&str> = asks
        .iter()
        .filter(|ask| ask.skipped.is_none())
        .map(|ask| ask.cfg.name.as_str())
        .collect();
    if let Some(log) = log.as_mut().filter(|_| !asked.is_empty()) {
        log.say(
            Paint::Dim,
            &format!("Connecting to {}…", strip_control(&asked.join(", "))),
        );
    }
    let mut waiting: Vec<(usize, String)> = Vec::new();
    let (tx, rx) = mpsc::channel();
    for (at, ask) in asks.into_iter().enumerate() {
        waiting.push((at, ask.cfg.name.clone()));
        let (tx, sid) = (tx.clone(), sid.to_string());
        thread::spawn(move || {
            let name = ask.cfg.name.clone();
            let answer = ask.answer();
            let _ = tx.send((at, name, landed(ask, answer, &sid)));
        });
    }
    drop(tx);
    let mut joining = Joining { rx, waiting };
    // In config order, with each one's place beside it.
    let (mut order, mut providers): (Vec<usize>, Vec<Provider>) = (Vec::new(), Vec::new());
    let mut deadline: Option<Instant> = None;
    loop {
        crate::signals::exit_if_requested();
        if joining.waiting.is_empty() || settled(&providers, picks) {
            break;
        }
        let got = match deadline {
            None => joining.rx.recv().map_err(|_| ()),
            Some(at) => joining
                .rx
                .recv_timeout(at.saturating_duration_since(Instant::now()))
                .map_err(|_| ()),
        };
        let Ok((at, name, result)) = got else {
            break;
        };
        joining.waiting.retain(|(i, _)| *i != at);
        match result {
            Ok(provider) => {
                if let Some(log) = log.as_mut() {
                    log.say(Paint::Dim, &count_line(&provider));
                }
                let i = order.partition_point(|&o| o < at);
                order.insert(i, at);
                providers.insert(i, provider);
                deadline.get_or_insert_with(|| Instant::now() + CHOICE_WAIT);
            }
            Err(why) => {
                let line = format!("{}: {}\n", strip_control(&name), strip_control(&why));
                match log.as_mut() {
                    Some(log) => log.say(Paint::Red, &line),
                    None => crate::text::err(&line),
                }
            }
        }
    }
    let late: Vec<&str> = joining.waiting.iter().map(|(_, n)| n.as_str()).collect();
    if let Some(log) = log
        .as_mut()
        .filter(|_| !late.is_empty() && !providers.is_empty())
    {
        log.say(
            Paint::Dim,
            &format!("Still connecting to {}", strip_control(&late.join(", "))),
        );
    }
    (providers, joining)
}

/// Whether the start can choose now: something answered, and the first choice
/// configured is either met or there is none.
fn settled(providers: &[Provider], picks: [Option<&str>; 3]) -> bool {
    !providers.is_empty()
        && picks
            .iter()
            .flatten()
            .next()
            .is_none_or(|spec| find(providers, spec).is_some())
}

/// What a provider's one line says when it answers.
pub(crate) fn count_line(provider: &Provider) -> String {
    format!(
        "{}: {} model{}",
        strip_control(&provider.name),
        provider.models.len(),
        plural(provider.models.len())
    )
}

/// An answer made into the provider a session holds, or the reason it is not.
fn landed(ask: Ask, answer: Answer, sid: &str) -> Result<Provider, String> {
    match answer {
        Answer::Models(models) if models.is_empty() => Err("no models".into()),
        Answer::Models(models) => Ok(Provider {
            name: ask.cfg.name.clone(),
            fields: request_fields(&ask.cfg, sid),
            cfg: ask.cfg,
            ep: ask.ep,
            key: ask.key,
            headers: ask.headers,
            models,
        }),
        Answer::Skipped(why) | Answer::Failed(why) => Err(why),
    }
}

/// The providers a start did not wait for, still being asked. Their answers
/// land while the session runs and join it then.
pub(crate) struct Joining {
    rx: mpsc::Receiver<Landed>,
    waiting: Vec<(usize, String)>,
}

impl Joining {
    /// The answers that landed since the last look, by name, for providers
    /// still waited on: one `/provider` replaced or removed is not.
    pub(crate) fn take(&mut self) -> Vec<(String, Result<Provider, String>)> {
        let mut out = Vec::new();
        while let Ok((at, name, result)) = self.rx.try_recv() {
            if let Some(i) = self.waiting.iter().position(|(i, _)| *i == at) {
                self.waiting.remove(i);
                out.push((name, result));
            }
        }
        out
    }

    /// Stop waiting for a provider `/provider` changed: its old answer is stale.
    pub(crate) fn forget(&mut self, name: &str) {
        self.waiting.retain(|(_, n)| n != name);
    }

    pub(crate) fn done(&self) -> bool {
        self.waiting.is_empty()
    }
}

// ---- provider setup ----

/// What `/provider` changed in the file, for the session to apply to the
/// providers it holds. The provider is there when it answered the check.
pub(crate) enum Change {
    Added(Option<Provider>),
    Edited {
        old: String,
        provider: Option<Provider>,
    },
    Removed(String),
}

/// What setup has to go on: a hosted preset's fixed entry, or the fields of an
/// endpoint the user types.
enum Draft {
    Fixed(String, serde_json::Value),
    Typed(config::Endpoint),
}

/// A line the first start says: on the screen it is asking on, and kept for
/// the transcript that screen cannot outlive.
fn keep(log: &mut StartLog, screen: &mut ui::Screen, text: &str, err: bool) {
    log.say(if err { Paint::Red } else { Paint::Plain }, text);
    if err {
        screen.error(text);
    } else {
        screen.output(text);
    }
}

/// The first start: no file, and a terminal to ask on. The chooser comes back
/// after every provider, and Esc ends it; nothing added writes nothing, so the
/// next start asks again. The keys are the screen's only while it asks: the
/// MCP approval later in the start reads stdin itself.
fn first_run(log: &mut StartLog) -> Result<(), String> {
    let mut screen = ui::Screen::new().map_err(|e| format!("cannot take the terminal: {e}"))?;
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let (_, keys) = repl::spawn_keys(tx, stop.clone());
    let Some(file) = config::path() else {
        return Err(
            "no config directory: neither XDG_CONFIG_HOME nor HOME names an absolute directory"
                .into(),
        );
    };
    keep(
        log,
        &mut screen,
        &format!(
            "No config at {}. Add the providers axe should use: a key is read from the \
             environment, never written to the file.\n",
            file.display()
        ),
        false,
    );
    let sid = session_id();
    let mut added = 0;
    while let Some(change) = add(&mut screen, &rx, &sid, log) {
        if change.is_some() {
            added += 1;
            keep(
                log,
                &mut screen,
                "Add another provider, or Esc to finish\n",
                false,
            );
        }
    }
    screen.close();
    stop.store(true, Ordering::SeqCst);
    let _ = keys.join();
    if added == 0 {
        return Err(format!(
            "no provider configured, so nothing was written to {}",
            file.display()
        ));
    }
    Ok(())
}

/// Pick a preset and save it: `None` when the chooser was closed, `Some(None)`
/// when what followed was given up.
pub(crate) fn add(
    screen: &mut ui::Screen,
    rx: &mpsc::Receiver<Event>,
    sid: &str,
    log: &mut StartLog,
) -> Option<Option<Change>> {
    let items: Vec<(String, String)> = config::PRESETS
        .iter()
        .map(|(key, row)| (key.to_string(), row.to_string()))
        .collect();
    let picked = choose(
        screen,
        rx,
        &Chooser {
            title: "Add a provider",
            verb: "narrow",
            query: "",
            on: None,
            remove: None,
        },
        |query| narrow(&items, query),
    )?;
    let draft = match config::preset(&picked) {
        Some(entry) => Draft::Fixed(picked, entry),
        None => Draft::Typed(config::Endpoint {
            name: String::new(),
            base_url: String::new(),
            api_key_env: String::new(),
            models_url: String::new(),
        }),
    };
    Some(settle(screen, rx, sid, None, draft, log).map(Change::Added))
}

/// `/provider`: add one, or edit or remove a configured one. The provider the
/// session runs on is neither edited nor removed under it.
pub(crate) fn manage(
    screen: &mut ui::Screen,
    rx: &mpsc::Receiver<Event>,
    sid: &str,
    in_use: &str,
) -> Option<Change> {
    let doc = match config::document() {
        Ok(doc) => doc,
        Err(e) => {
            screen.error(&format!("axe: {e}\n"));
            return None;
        }
    };
    let entries = config::entries(&doc);
    let mut items = vec![("add".to_string(), "Add a provider".to_string())];
    for (name, entry) in &entries {
        if !config::is_preset(name) {
            let url = entry["base_url"].as_str().unwrap_or("");
            items.push((format!("edit:{name}"), format!("Edit {name}  ({url})")));
        }
        items.push((format!("remove:{name}"), format!("Remove {name}")));
    }
    let picked = choose(
        screen,
        rx,
        &Chooser {
            title: "Providers",
            verb: "narrow",
            query: "",
            on: None,
            remove: None,
        },
        |query| narrow(&items, query),
    )?;
    // An answer here is in the transcript it was said on; there is nothing to
    // keep for a screen that is still up.
    let mut said = StartLog::default();
    if picked == "add" {
        return add(screen, rx, sid, &mut said).flatten();
    }
    let (action, name) = picked.split_once(':')?;
    if name == in_use {
        screen.error(&format!(
            "axe: {name} is the provider in use; switch model first\n"
        ));
        return None;
    }
    let entry = entries.iter().find(|(n, _)| n == name)?.1.clone();
    match action {
        "edit" => {
            let draft = Draft::Typed(config::Endpoint::of(name, &entry));
            settle(screen, rx, sid, Some(name), draft, &mut said).map(|provider| Change::Edited {
                old: name.to_string(),
                provider,
            })
        }
        _ => {
            let confirm = vec![
                ("remove".to_string(), format!("Remove {name}")),
                ("keep".to_string(), "Keep it".to_string()),
            ];
            let answer = choose(
                screen,
                rx,
                &Chooser {
                    title: &format!("Remove {name}?"),
                    verb: "narrow",
                    query: "",
                    on: None,
                    remove: None,
                },
                |q| narrow(&confirm, q),
            )?;
            if answer != "remove" {
                return None;
            }
            let mut doc = doc;
            match config::remove(&mut doc, name).and_then(|()| config::save(&doc)) {
                Ok(()) => {
                    screen.output(&format!("◦ Removed {name}\n"));
                    Some(Change::Removed(name.to_string()))
                }
                Err(e) => {
                    screen.error(&format!("axe: {e}\n"));
                    None
                }
            }
        }
    }
}

/// Ask for what the draft lacks, check the provider answers, and save. A
/// failed check offers a retry, an edit of what was typed, saving anyway, or
/// giving up. `old` is the entry an edit replaces, whose other keys it keeps.
fn settle(
    screen: &mut ui::Screen,
    rx: &mpsc::Receiver<Event>,
    sid: &str,
    old: Option<&str>,
    mut draft: Draft,
    log: &mut StartLog,
) -> Option<Option<Provider>> {
    let mut ask = matches!(draft, Draft::Typed(_));
    loop {
        let mut doc = match config::document() {
            Ok(doc) => doc,
            Err(e) => {
                keep(log, screen, &format!("axe: {e}\n"), true);
                return None;
            }
        };
        let (name, entry) = match &mut draft {
            Draft::Fixed(name, entry) => (name.clone(), entry.clone()),
            Draft::Typed(fields) => {
                if ask {
                    *fields = endpoint(screen, rx, fields)?;
                }
                let previous = old.and_then(|old| doc["providers"].get(old)).cloned();
                (fields.name.clone(), fields.entry(previous.as_ref()))
            }
        };
        let pc = match config::put(&mut doc, old, &name, entry) {
            Ok(pc) => pc,
            Err(e) => {
                keep(log, screen, &format!("axe: {e}\n"), true);
                match draft {
                    Draft::Typed(_) => {
                        ask = true;
                        continue;
                    }
                    Draft::Fixed(..) => return None,
                }
            }
        };
        screen.set_status(&format!("Checking {name}"));
        screen.repaint();
        // The check is a provider request with a ten-second bound: the prompt
        // stays live and keys are folded into a line while it runs, never a
        // frozen screen.
        let cancel = crate::http::Cancel::new();
        let mut ended = false;
        let (checked, line) = std::thread::scope(|scope| {
            let handle = scope.spawn(|| connect(&pc, sid));
            let (joined, line) = crate::repl::pump(
                screen,
                rx,
                &cancel,
                handle,
                &mut crate::repl::Shown::default(),
                &mut ended,
            );
            (
                joined.unwrap_or_else(|| Err("the check panicked".into())),
                line,
            )
        });
        if let Some(line) = line {
            // A line typed while the check ran is not lost.
            screen.insert_text(&line);
        }
        screen.set_status("");
        let provider = match checked {
            Ok(provider) => {
                keep(
                    log,
                    screen,
                    &format!(
                        "✓ {name}: {} model{}\n",
                        provider.models.len(),
                        plural(provider.models.len())
                    ),
                    false,
                );
                Some(provider)
            }
            Err(e) => {
                keep(
                    log,
                    screen,
                    &format!("axe: {name}: {}\n", strip_control(&e)),
                    true,
                );
                let mut options = vec![("retry".to_string(), "Retry".to_string())];
                if matches!(draft, Draft::Typed(_)) {
                    options.push(("edit".to_string(), "Edit".to_string()));
                }
                options.push(("save".to_string(), "Save anyway".to_string()));
                options.push(("cancel".to_string(), "Cancel".to_string()));
                let answer = choose(
                    screen,
                    rx,
                    &Chooser {
                        title: &format!("{name} did not answer"),
                        verb: "narrow",
                        query: "",
                        on: None,
                        remove: None,
                    },
                    |q| narrow(&options, q),
                )?;
                match answer.as_str() {
                    "retry" => {
                        ask = false;
                        continue;
                    }
                    "edit" => {
                        ask = true;
                        continue;
                    }
                    "save" => None,
                    _ => return None,
                }
            }
        };
        return match config::save(&doc) {
            Ok(()) => {
                keep(
                    log,
                    screen,
                    &format!(
                        "◦ Saved {name} to {}\n",
                        config::path()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|| "(no config directory)".to_string())
                    ),
                    false,
                );
                Some(provider)
            }
            Err(e) => {
                keep(log, screen, &format!("axe: {e}\n"), true);
                None
            }
        };
    }
}

/// The fields of an OpenAI-compatible endpoint, one prompt each; Esc gives up.
fn endpoint(
    screen: &mut ui::Screen,
    rx: &mpsc::Receiver<Event>,
    was: &config::Endpoint,
) -> Option<config::Endpoint> {
    let name = repl::field(screen, rx, "Name:", &was.name)?;
    let base_url = repl::field(screen, rx, "Base URL (with /v1):", &was.base_url)?;
    let api_key_env = repl::field(
        screen,
        rx,
        "API key variable (blank: no key):",
        &was.api_key_env,
    )?;
    let models = if was.models_url.is_empty() {
        derived_models_url(&base_url)
    } else {
        was.models_url.clone()
    };
    Some(config::Endpoint {
        name,
        base_url,
        api_key_env,
        models_url: repl::field(
            screen,
            rx,
            "Models URL (blank: base URL + /models):",
            &models,
        )?,
    })
}

/// What a blank `models_url` resolves to, prefilled so Enter accepts it.
fn derived_models_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.is_empty() {
        String::new()
    } else {
        format!("{base}/models")
    }
}

/// The body fields a request carries because of what the provider is, never
/// what the session is: the id its cache routes by, and the retention flag.
/// The answer's ceiling is not here — a summary request is deliberately
/// uncapped — so it is added per request in `main`.
fn request_fields(cfg: &config::ProviderConfig, sid: &str) -> Value {
    let mut fields = serde_json::Map::new();
    if let Some(field) = &cfg.session_field {
        fields.insert(field.clone(), json!(sid));
    }
    if let Some(store) = cfg.store {
        fields.insert("store".to_string(), json!(store));
    }
    if let Some(retention) = &cfg.prompt_cache_retention {
        fields.insert("prompt_cache_retention".to_string(), json!(retention));
    }
    if cfg.stream_usage == Some(false) {
        // A null extra field is one `api::chat` leaves out entirely: a strict
        // server that refuses `stream_options` gets a request without it.
        fields.insert("stream_options".to_string(), Value::Null);
    }
    Value::Object(fields)
}

pub(crate) fn resolve(
    providers: &[Provider],
    picks: [Option<&str>; 3],
    log: &mut Option<StartLog>,
) -> (usize, String) {
    let mut any = false;
    for spec in picks.iter().flatten().copied() {
        any = true;
        if let Some(hit) = find(providers, spec) {
            return hit;
        }
        warn(log, &format!("model {spec:?} not available"));
    }
    let first = (0, providers[0].models[0].id.clone());
    if any {
        warn(
            log,
            &format!(
                "no configured model is available, using {}",
                place(providers, first.0, &first.1)
            ),
        );
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The check fails, the menu is offered, and "save anyway" writes the
    /// entry the user asked for instead of getting stuck in setup.
    #[test]
    fn a_failed_check_offers_the_menu_and_save_anyway_writes() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        crate::state::testenv::home("startup-settle", |home| {
            let (tx, rx) = mpsc::channel();
            // The keys come after the check has finished: the wait consumes
            // events too.
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                for ch in "save".chars() {
                    let key = KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE);
                    let _ = tx.send(Event::Key(key));
                }
                // The first Enter narrows the menu to the one row; the second
                // takes it.
                for _ in 0..2 {
                    let _ = tx.send(Event::Key(KeyEvent::new(
                        KeyCode::Enter,
                        KeyModifiers::NONE,
                    )));
                }
            });
            let mut screen = ui::Screen::test_screen(60, 20);
            let mut log = StartLog::default();
            // A loopback port nothing listens on: the check fails at once.
            let draft = Draft::Fixed("m".into(), json!({ "base_url": "http://127.0.0.1:1/v1" }));
            let settled = settle(&mut screen, &rx, "sid", None, draft, &mut log);
            let rows = screen.transcript();
            assert!(
                matches!(settled, Some(None)),
                "save anyway returns no provider to apply at once: {rows:?}"
            );
            let doc = config::document().unwrap();
            assert_eq!(doc["providers"]["m"]["base_url"], "http://127.0.0.1:1/v1");
            // The failure was named, and the save said where it went.
            let rows = screen.transcript();
            assert!(
                rows.iter().any(|row| row.contains("Connection refused")),
                "{rows:?}"
            );
            assert!(
                rows.iter().any(|row| row.contains("Saved m to")),
                "{rows:?}"
            );
            assert!(home.join("config").exists());
        });
    }

    #[test]
    fn a_catalog_shape_supplies_and_clamps_the_level() {
        let cfg = config::ProviderConfig {
            name: "local".into(),
            base_url: "http://llm.local:8000/v1".into(),
            api_key_env: None,
            models_url: None,
            session_header: None,
            session_field: None,
            max_tokens: None,
            max_tokens_field: None,
            store: None,
            prompt_cache_retention: None,
            stream_usage: None,
            thinking: Vec::new(),
        };
        let shape = crate::catalog::Shape {
            mask: 1 << 2 | 1 << 4 | 1 << 6,
            toggle: true,
            default: Some("high".into()),
        };
        assert_eq!(
            settle_level(&cfg, Some(&shape), None).as_deref(),
            Some("high")
        );
        assert_eq!(
            settle_level(&cfg, Some(&shape), Some("medium".into())).as_deref(),
            Some("high")
        );
        assert_eq!(
            settle_level(&cfg, Some(&shape), Some("max".into())).as_deref(),
            Some("max")
        );
        // A provider table keeps its old meaning: unset stays unset.
        let mut table = cfg.clone();
        table.thinking = vec![("high".into(), json!({"reasoning_effort": "high"}))];
        assert_eq!(settle_level(&table, Some(&shape), None), None);
        assert_eq!(
            settle_level(&table, Some(&shape), Some("low".into())).as_deref(),
            Some("low")
        );
    }

    #[test]
    fn the_mcp_row_names_every_server_and_counts_the_loaded() {
        use crate::mcp::Standing;
        assert!(mcp_row(&[]).is_none());
        let row = mcp_row(&[
            ("github".into(), Standing::Loaded(26)),
            ("ha".into(), Standing::NotLoaded),
            ("mail".into(), Standing::Failed),
        ])
        .unwrap();
        let text: Vec<&str> = row.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(text.concat(), "mcp: github 26  ha  mail");
        // A server that failed is red, one waiting for `/mcp load` is dim.
        assert_eq!(row[5].0, Paint::Red);
        assert_eq!(row[3].0, Paint::Dim);
    }

    fn provider(name: &str, models: &[&str]) -> Provider {
        Provider {
            name: name.to_string(),
            cfg: config::ProviderConfig {
                name: name.to_string(),
                base_url: "http://p".into(),
                api_key_env: None,
                models_url: None,
                session_header: None,
                session_field: None,
                max_tokens: None,
                max_tokens_field: None,
                store: None,
                prompt_cache_retention: None,
                stream_usage: None,
                thinking: Vec::new(),
            },
            fields: serde_json::json!({}),
            ep: http::parse_url("http://p").expect("endpoint"),
            key: None,
            headers: Vec::new(),
            models: models
                .iter()
                .map(|id| api::ModelInfo {
                    id: id.to_string(),
                    context: None,
                })
                .collect(),
        }
    }

    /// The request-shaping keys reach the body from the config, once: the cache
    /// once published a field name here and no test could have seen the mapping
    /// drop it.
    #[test]
    fn the_providers_fields_carry_the_session_and_retention() {
        let mut cfg = provider("p", &["p/one"]).cfg;
        assert!(
            request_fields(&cfg, "sid").as_object().unwrap().is_empty(),
            "nothing configured, nothing sent"
        );
        cfg.session_field = Some("prompt_cache_key".into());
        cfg.store = Some(false);
        let fields = request_fields(&cfg, "abc123");
        assert_eq!(fields["prompt_cache_key"], "abc123");
        assert_eq!(fields["store"], false);
        // The value is the session id, never the header's.
        cfg.session_header = Some("x-session".into());
        let fields = request_fields(&cfg, "abc123");
        assert!(fields.get("x-session").is_none(), "{fields}");
        assert_eq!(fields.as_object().unwrap().len(), 2, "{fields}");
    }

    #[test]
    fn a_start_waits_only_for_the_first_choice() {
        let a = provider("a", &["x"]);
        let b = provider("b", &["y"]);
        assert!(!settled(&[], [None, None, None]));
        assert!(settled(std::slice::from_ref(&a), [None, None, None]));
        assert!(settled(std::slice::from_ref(&a), [None, Some("a/x"), None]));
        assert!(settled(std::slice::from_ref(&a), [Some("x"), None, None]));
        // The first choice is b's: a second choice already met does not count.
        assert!(!settled(
            std::slice::from_ref(&a),
            [Some("b/y"), Some("a/x"), None]
        ));
        assert!(settled(&[a, b], [Some("b/y"), Some("a/x"), None]));
    }

    #[test]
    fn a_choice_that_names_nothing_passes_to_the_next_source() {
        let providers = vec![
            provider("p", &["p/one", "p/two"]),
            provider("q", &["q/one"]),
        ];
        // The directory's pin, when a provider still offers it.
        assert_eq!(
            resolve(&providers, [Some("q/one"), None, None], &mut None),
            (1, "q/one".to_string())
        );
        // A pin for a model that went away is passed over for the default,
        // not for the first model the first provider happens to list.
        assert_eq!(
            resolve(&providers, [Some("gone/x"), Some("p/two"), None], &mut None),
            (0, "p/two".to_string())
        );
        // The default is passed over too, for the config's seed.
        assert_eq!(
            resolve(&providers, [None, Some("gone/x"), Some("q/one")], &mut None),
            (1, "q/one".to_string())
        );
        // Nothing resolves: the first model of the first provider.
        assert_eq!(
            resolve(
                &providers,
                [Some("gone/x"), None, Some("gone/y")],
                &mut None
            ),
            (0, "p/one".to_string())
        );
        assert_eq!(
            resolve(&providers, [None, None, None], &mut None),
            (0, "p/one".to_string())
        );
    }
}
