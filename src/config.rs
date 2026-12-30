//! The one config file: load, validate, resolve `agents` and `skills`, and
//! read provider keys and thinking levels.
//!
//! The file is input and strictly checked where it matters: a known key of the
//! wrong type is an error, and so is a literal `api_key`; a key the file does
//! not define is ignored and named by one startup warning, never fatal.

use std::env;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

/// One provider: the same OpenAI-compatible API, with the differences
/// expressed as data.
#[derive(Clone)]
pub struct ProviderConfig {
    pub name: String,
    /// The API root, with no trailing slash: `chat/completions` hangs off it.
    pub base_url: String,
    /// The variable holding the bearer token; unset means no key is sent.
    pub api_key_env: Option<String>,
    /// Where the model list lives when it is not `base_url/models`.
    pub models_url: Option<String>,
    /// A header that carries a stable session id the provider wants echoed.
    pub session_header: Option<String>,
    /// A body field that carries the same id, for a provider that routes its
    /// cache by it (`prompt_cache_key`).
    pub session_field: Option<String>,
    /// Tokens an answer may take: `None` or `Some(0)` sends no ceiling.
    pub max_tokens: Option<u64>,
    /// The field `max_tokens` travels in: `max_tokens` unless a provider wants
    /// OpenAI's `max_completion_tokens`.
    pub max_tokens_field: Option<String>,
    /// Retain the request on the provider's side, when the provider defaults
    /// to keeping it.
    pub store: Option<bool>,
    /// How long the provider keeps the prompt cached, when it lets a request
    /// say (OpenAI's `prompt_cache_retention`, e.g. `24h`).
    pub prompt_cache_retention: Option<String>,
    /// Whether the stream asks for the final usage chunk: `None`/`true` send
    /// `stream_options.include_usage`; `false` leaves the field out, for a
    /// server that refuses it.
    pub stream_usage: Option<bool>,
    /// Level name -> JSON object merged into the request body.
    pub thinking: Vec<(String, Value)>,
}

/// Tokens kept in reserve below the window before a session compacts on its
/// own — pi's default, widened to a provider's larger `max_tokens`. A window
/// with less than half of it to spare uses half.
pub const COMPACT_RESERVE: u64 = 16_384;

/// Tokens of the newest conversation `/compact` keeps verbatim beside the
/// summary, cut at a user or assistant message — pi's default. A history that
/// is smaller than this is summarized whole, which is what compaction is for.
pub const COMPACT_KEEP: u64 = 20_000;

impl ProviderConfig {
    /// Extra request-body fields for a thinking level. `None` means "let the
    /// provider default apply" — true for an unset level and for `off`.
    pub fn thinking_body(&self, level: Option<&str>) -> Option<Value> {
        let level = level?;
        let (_, body) = self.thinking.iter().find(|(name, _)| name == level)?;
        match body {
            Value::Object(map) if map.is_empty() => None,
            other => Some(other.clone()),
        }
    }

    pub fn resolved_key(&self) -> Option<String> {
        let var = self.api_key_env.as_ref()?;
        env::var(var).ok().filter(|s| !s.is_empty())
    }
}

/// How a finished turn reaches the user when the terminal is out of sight.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Via {
    /// BEL: every terminal has it, and tmux passes it on by itself.
    Bell,
    /// `OSC 9`, iTerm2's: a body and no title.
    Osc9,
    /// `OSC 777;notify`, rxvt's: a title and a body.
    Osc777,
}

/// `"notify"`: the escape a turn ends with once it ran `after` or longer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Notify {
    pub via: Via,
    pub after: Duration,
}

/// The wait before a finished turn pings when `"after"` says nothing: long
/// enough that an answer someone watched arrive does not.
pub const NOTIFY_AFTER: u64 = 15;

pub struct Search {
    /// Brave Search API token, resolved from `api_key_env`.
    /// `None` sends queries to DuckDuckGo.
    pub brave_key: Option<String>,
}

/// The file as a whole. Everything here is input: axe writes the file only
/// through `/provider` and first-run setup, never from what it parsed.
pub struct Config {
    pub providers: Vec<ProviderConfig>,
    /// The model a directory starts on when nothing narrower was chosen.
    pub model: Option<String>,
    /// Whether a session starts in explore mode (`read` and a read-only
    /// `bash`). On unless the config sets `"explore_by_default": false`.
    pub explore_by_default: bool,
    /// Program names explore mode may execute beyond `sandbox::COMMANDS`.
    pub explore_commands: Vec<String>,
    /// Web search: Brave when a token resolves, DuckDuckGo otherwise.
    pub search: Search,
    /// Model spec (`provider/id`) -> remembered thinking level.
    pub thinking: Vec<(String, String)>,
    /// Instructions appended after `agents` and the project file.
    pub system: Option<String>,
    /// A global `AGENTS.md`-style file, read before the project's.
    pub agents: Option<PathBuf>,
    /// Extra skill directories or `SKILL.md` files, scanned after the
    /// default user locations.
    pub skills: Vec<PathBuf>,
    /// The terminal notification a long turn ends with; `None` is silence.
    pub notify: Option<Notify>,
    /// Keys the file carried that axe does not define: ignored, and named by
    /// the startup line so a typo is never silent.
    pub unknown: Vec<String>,
}

/// The user's home directory, when the environment names an absolute one.
pub(crate) fn home() -> Option<PathBuf> {
    env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// `~` and `~/…` name the home directory, with the home given (so every
/// caller answers the same when there is none: the text is left as written).
pub(crate) fn expand_home_in(raw: &str, home: Option<&Path>) -> String {
    let Some(home) = home else {
        return raw.to_string();
    };
    let home = home.display().to_string();
    let home = home.trim_end_matches('/');
    if raw == "~" {
        return if home.is_empty() {
            "/".to_string()
        } else {
            home.to_string()
        };
    }
    match raw.strip_prefix("~/") {
        Some(rest) => format!("{home}/{rest}"),
        None => raw.to_string(),
    }
}

/// `~` in a path from the config, a command line or a tool call: one rule.
pub(crate) fn expand_home(raw: &str) -> String {
    expand_home_in(raw, home().as_deref())
}

/// The config file's path, or `None` when neither `XDG_CONFIG_HOME` nor
/// `HOME` names an absolute directory: a relative path would let the working
/// directory supply the "global" config — a repository shipping
/// `.config/axe/config.json` or `mcp.json` would be read as the user's.
pub fn path() -> Option<PathBuf> {
    if let Ok(dir) = env::var("XDG_CONFIG_HOME") {
        let dir = PathBuf::from(dir);
        if !dir.as_os_str().is_empty() && dir.is_absolute() {
            return Some(dir.join("axe/config.json"));
        }
    }
    Some(home()?.join(".config/axe/config.json"))
}

/// The startup line for a run with no config path, when there is none.
pub fn unkept() -> Option<&'static str> {
    path().is_none().then_some(
        "neither XDG_CONFIG_HOME nor HOME names an absolute directory: no config is read or \
         written",
    )
}

const EXAMPLE: &str = r#"{
  "providers": {
    "deepseek": {
      "base_url": "https://api.deepseek.com",
      "api_key_env": "DEEPSEEK_API_KEY"
    },
    "opencode-go": {
      "base_url": "https://opencode.ai/inference/go/openai/v1",
      "models_url": "https://opencode.ai/inference/go/v1/models",
      "api_key_env": "OPENCODE_API_KEY",
      "session_header": "x-opencode-session"
    },
    "fireworks": {
      "base_url": "https://api.fireworks.ai/inference/v1",
      "api_key_env": "FIREWORKS_API_KEY"
    },
    "mistral": {
      "base_url": "https://api.mistral.ai/v1",
      "api_key_env": "MISTRAL_API_KEY"
    }
  },
  "explore_by_default": true,
  "explore_commands": [],
  "search": {
    "brave": {
      "api_key_env": "BRAVE_SEARCH_API_KEY"
    }
  },
  "thinking": {},
  "system": null,
  "agents": null,
  "skills": []
}"#;

/// The providers setup offers, in its order: the endpoint the user describes
/// first, then the hosted ones, whose entries are fixed and whose key only the
/// environment holds.
pub const PRESETS: &[(&str, &str)] = &[
    (COMPATIBLE, "OpenAI-compatible endpoint"),
    ("deepseek", "DeepSeek  (key from $DEEPSEEK_API_KEY)"),
    ("opencode-go", "OpenCode Go  (key from $OPENCODE_API_KEY)"),
    ("fireworks", "Fireworks  (key from $FIREWORKS_API_KEY)"),
    ("mistral", "Mistral  (key from $MISTRAL_API_KEY)"),
];

/// The preset whose entry the user types.
pub const COMPATIBLE: &str = "compatible";

/// A hosted preset's entry, the same one the example file carries; `None` for
/// the endpoint the user describes.
pub fn preset(name: &str) -> Option<Value> {
    let example: Value = serde_json::from_str(EXAMPLE).expect("the example config parses");
    example["providers"].get(name).cloned()
}

/// Whether the entry is one setup fills in by itself, so there is nothing to
/// edit: the preset names, which the user never types.
pub fn is_preset(name: &str) -> bool {
    preset(name).is_some()
}

/// The fields setup asks for an OpenAI-compatible endpoint, in order.
pub struct Endpoint {
    pub name: String,
    pub base_url: String,
    pub api_key_env: String,
    pub models_url: String,
}

impl Endpoint {
    /// What an existing entry holds, for editing it.
    pub fn of(name: &str, entry: &Value) -> Endpoint {
        let text = |key: &str| entry[key].as_str().unwrap_or("").to_string();
        Endpoint {
            name: name.to_string(),
            base_url: text("base_url"),
            api_key_env: text("api_key_env"),
            models_url: text("models_url"),
        }
    }

    /// The entry, laid over `old` so the keys setup does not ask for — a
    /// thinking table, a ceiling — survive an edit. A blank field is unset.
    pub fn entry(&self, old: Option<&Value>) -> Value {
        let mut map = match old {
            Some(Value::Object(map)) => map.clone(),
            _ => serde_json::Map::new(),
        };
        for (key, value) in [
            ("base_url", &self.base_url),
            ("api_key_env", &self.api_key_env),
            ("models_url", &self.models_url),
        ] {
            if value.is_empty() {
                map.remove(key);
            } else {
                map.insert(key.to_string(), Value::String(value.clone()));
            }
        }
        Value::Object(map)
    }
}

/// The file as a document, for setup to change. A missing file is the
/// example without its providers: setup writes the file it would have created.
pub fn document() -> Result<Value, String> {
    let p = path().ok_or(NO_CONFIG_DIR)?;
    match fs::read_to_string(&p) {
        Ok(raw) => {
            if let Some(key) = duplicate_key(&raw) {
                return Err(format!(
                    "{}: duplicate key \"{key}\" (the last one would win silently)",
                    p.display()
                ));
            }
            serde_json::from_str(&raw).map_err(|e| format!("invalid JSON in {}: {e}", p.display()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut doc: Value = serde_json::from_str(EXAMPLE).map_err(|e| e.to_string())?;
            doc["providers"] = Value::Object(serde_json::Map::new());
            Ok(doc)
        }
        Err(e) => Err(format!("cannot read {}: {e}", p.display())),
    }
}

/// The providers object of a document, refused for a file that names its one
/// endpoint with a top-level `base_url`: adding beside it would make the file
/// say the same thing two ways.
fn providers_of(doc: &mut Value) -> Result<&mut serde_json::Map<String, Value>, String> {
    if doc.get("base_url").is_some_and(|url| !url.is_null()) {
        return Err(format!(
            "{} names its provider with a top-level \"base_url\"; move it under \
             \"providers\" first",
            path()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "the config".to_string())
        ));
    }
    if doc["providers"].is_null() {
        doc["providers"] = Value::Object(serde_json::Map::new());
    }
    doc["providers"]
        .as_object_mut()
        .ok_or_else(|| "\"providers\" must be an object".to_string())
}

/// The provider entries a document holds, by name.
pub fn entries(doc: &Value) -> Vec<(String, Value)> {
    match doc["providers"].as_object() {
        Some(map) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        None => Vec::new(),
    }
}

/// Put `entry` under `name`, replacing `old` when an edit renamed it, and
/// return what it parses to: a document that would not load is never written.
pub fn put(
    doc: &mut Value,
    old: Option<&str>,
    name: &str,
    entry: Value,
) -> Result<ProviderConfig, String> {
    let parsed = parse_provider(name, &entry)?;
    let map = providers_of(doc)?;
    if old != Some(name) && map.contains_key(name) {
        return Err(format!("a provider named \"{name}\" already exists"));
    }
    if let Some(old) = old {
        map.remove(old);
    }
    map.insert(name.to_string(), entry);
    Ok(parsed)
}

pub fn remove(doc: &mut Value, name: &str) -> Result<(), String> {
    providers_of(doc)?
        .remove(name)
        .map(|_| ())
        .ok_or_else(|| format!("no provider named \"{name}\""))
}

/// Replace the file with `doc`: owner-only, beside it then renamed, so a crash
/// leaves the old file rather than half of the new one.
pub fn save(doc: &Value) -> Result<(), String> {
    let p = path().ok_or(NO_CONFIG_DIR)?;
    if let Some(dir) = p.parent() {
        if !dir.exists() {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }
    let text = serde_json::to_string_pretty(doc).map_err(|e| e.to_string())?;
    crate::mcp::write_atomic(&p, &format!("{text}\n"), true)
}

const NO_CONFIG_DIR: &str =
    "no config directory: neither XDG_CONFIG_HOME nor HOME names an absolute directory";

const AGENTS_LIMIT: usize = 48 * 1024;

/// Read an AGENTS.md-style file. Best-effort: a missing file is silent, other
/// errors and truncation are warnings. Capped so one file cannot flood context.
pub fn read_agents(file: &Path, warnings: &mut Vec<String>) -> Option<String> {
    let text = match fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => {
            // The warning goes back to the caller: a start with a screen is
            // still building its transcript, and `warn` here would write to
            // stderr under the alternate screen.
            warnings.push(format!("cannot read {}: {e}", file.display()));
            return None;
        }
    };
    if text.trim().is_empty() {
        return None;
    }
    if text.len() > AGENTS_LIMIT {
        warnings.push(format!(
            "{} is {} bytes, truncated to {}",
            file.display(),
            text.len(),
            AGENTS_LIMIT
        ));
        // The model reads the cap too: instructions that stop mid-sentence
        // otherwise read like instructions that end there.
        let marker = "\n...[instructions truncated at 48 KiB]...\n";
        let mut cut = AGENTS_LIMIT.saturating_sub(marker.len());
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        return Some(format!("{}{marker}", &text[..cut]));
    }
    Some(text)
}

/// Nearest `AGENTS.md` at or above `dir`, stopping at the repository root like
/// every other project input; without a `.git` only `dir` counts. A symlink is
/// not read: a repository could aim it at a file the user never meant to send.
pub fn find_agents(dir: &Path) -> Option<PathBuf> {
    let mut at_repo = false;
    let mut dirs: Vec<&Path> = Vec::new();
    for d in dir.ancestors() {
        dirs.push(d);
        if d.join(".git").exists() {
            at_repo = true;
            break;
        }
    }
    if !at_repo {
        dirs.truncate(1);
    }
    for d in dirs {
        let file = d.join("AGENTS.md");
        if let Ok(meta) = fs::symlink_metadata(&file) {
            if meta.file_type().is_file() {
                return Some(file);
            }
        }
    }
    None
}

/// Resolve a config path: `~` and `~/` are expanded, relative paths are
/// relative to the directory holding the config file.
fn resolve_path(raw: &str) -> PathBuf {
    if raw == "~" || raw.starts_with("~/") {
        return PathBuf::from(expand_home(raw));
    }
    let p = PathBuf::from(raw);
    if p.is_relative() {
        if let Some(dir) = path().and_then(|p| p.parent().map(Path::to_path_buf)) {
            return dir.join(p);
        }
    }
    p
}

/// The keys a file defines. A key not listed here is ignored, not refused: a
/// typo changes nothing, and the line startup prints naming it is what stops
/// that from being silent.
pub(crate) const TOP_KEYS: &[&str] = &[
    "providers",
    "base_url",
    "model",
    "explore_by_default",
    "explore_commands",
    "search",
    "thinking",
    "system",
    "agents",
    "skills",
    "notify",
];

pub(crate) const PROVIDER_KEYS: &[&str] = &[
    "base_url",
    "api_key_env",
    "models_url",
    "session_header",
    "session_field",
    "max_tokens",
    "max_tokens_field",
    "store",
    "prompt_cache_retention",
    "stream_usage",
    "thinking",
];

std::thread_local! {
    /// Keys the file carries that axe does not define, as they were read:
    /// ignored, and handed to `Config::unknown` for the startup line. A typo
    /// changes nothing, and it must not be silent either.
    static UNKNOWN: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The unknown keys read so far, in the order they were met.
fn take_unknown() -> Vec<String> {
    UNKNOWN.with(|seen| std::mem::take(&mut *seen.borrow_mut()))
}

/// A section of the file: an object, and its keys. Anything the file does not
/// define is recorded for the warning and left alone.
fn section<'a>(
    value: &'a Value,
    keys: &[&str],
    context: &str,
) -> Result<&'a serde_json::Map<String, Value>, String> {
    let Some(map) = value.as_object() else {
        return Err(format!("{context}must be an object"));
    };
    for key in map.keys() {
        if !keys.contains(&key.as_str()) {
            UNKNOWN.with(|seen| {
                seen.borrow_mut().push(format!(
                    "{context}unknown key \"{key}\" (axe takes {})",
                    keys.join(", ")
                ))
            });
        }
    }
    Ok(map)
}

/// A section that may be absent: `null` and a missing key are the same thing.
fn optional_section<'a>(
    value: &'a Value,
    keys: &[&str],
    context: &str,
) -> Result<Option<&'a serde_json::Map<String, Value>>, String> {
    match value.is_null() {
        true => Ok(None),
        false => section(value, keys, context).map(Some),
    }
}

fn object<'a>(
    value: &'a Value,
    context: &str,
) -> Result<Option<&'a serde_json::Map<String, Value>>, String> {
    match value {
        Value::Null => Ok(None),
        Value::Object(map) => Ok(Some(map)),
        _ => Err(format!("{context}must be an object")),
    }
}

/// A literal secret is a policy error, not a typo: the message says what to do
/// instead, so it is checked before the key list would call it unknown.
fn no_literal_key(value: &Value, context: &str) -> Result<(), String> {
    if value.get("api_key").is_some() {
        return Err(format!(
            "{context}\"api_key\" is not supported; put the secret in the environment and point \
             \"api_key_env\" at it"
        ));
    }
    Ok(())
}

/// An optional string, empty or absent meaning unset. Any other type is the
/// file's mistake, not a default to fall back on.
fn string_field(value: Option<&Value>, key: &str, context: &str) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone()).filter(|text| !text.is_empty())),
        Some(_) => Err(format!("{context}\"{key}\" must be a string")),
    }
}

fn bool_field(value: Option<&Value>, key: &str, context: &str) -> Result<Option<bool>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(format!("{context}\"{key}\" must be true or false")),
    }
}

fn parse_provider(name: &str, v: &Value) -> Result<ProviderConfig, String> {
    // The name is the first half of a `provider/id` spec, and that spec is how
    // a model is found: a name holding the separator (or one a spec cannot
    // carry) would make the provider's models unpickable, so it is refused at
    // the file rather than discovered in the chooser.
    if name.is_empty()
        || name.contains('/')
        || name.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(format!(
            "provider name {name:?} is not usable: it becomes the provider half of a \
             \"provider/id\" spec, so it cannot be empty, contain '/', or carry whitespace"
        ));
    }
    let context = format!("provider \"{name}\": ");
    no_literal_key(v, &context)?;
    section(v, PROVIDER_KEYS, &context)?;
    let base_url = string_field(v.get("base_url"), "base_url", &context)?
        .ok_or_else(|| format!("{context}missing \"base_url\""))?;
    let thinking = match object(&v["thinking"], &format!("{context}\"thinking\": "))? {
        Some(levels) => {
            let mut pairs = Vec::new();
            for (level, body) in levels {
                if !body.is_object() {
                    return Err(format!(
                        "{context}\"thinking.{level}\" must be an object merged into the \
                         request body"
                    ));
                }
                // A level is merged into the request body last, so it may add
                // provider fields but not replace the ones axe builds: a
                // `"stream": false` there would break every reply in silence.
                for key in ["model", "messages", "tools", "stream", "stream_options"] {
                    if body.get(key).is_some() {
                        return Err(format!(
                            "{context}\"thinking.{level}\" may not set \"{key}\": \
                             the request's own fields are axe's"
                        ));
                    }
                }
                pairs.push((level.clone(), body.clone()));
            }
            pairs
        }
        None => Vec::new(),
    };
    let max_tokens = match v.get("max_tokens") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let tokens = value.as_u64().filter(|tokens| *tokens <= 1_000_000);
            Some(tokens.ok_or_else(|| {
                format!("{context}\"max_tokens\" must be a number of tokens, 0 for none")
            })?)
        }
    };
    Ok(ProviderConfig {
        name: name.to_string(),
        base_url: base_url.trim_end_matches('/').to_string(),
        api_key_env: string_field(v.get("api_key_env"), "api_key_env", &context)?,
        models_url: string_field(v.get("models_url"), "models_url", &context)?,
        session_header: string_field(v.get("session_header"), "session_header", &context)?,
        session_field: string_field(v.get("session_field"), "session_field", &context)?,
        max_tokens,
        max_tokens_field: string_field(v.get("max_tokens_field"), "max_tokens_field", &context)?,
        store: bool_field(v.get("store"), "store", &context)?,
        prompt_cache_retention: string_field(
            v.get("prompt_cache_retention"),
            "prompt_cache_retention",
            &context,
        )?,
        stream_usage: bool_field(v.get("stream_usage"), "stream_usage", &context)?,
        thinking,
    })
}

pub fn load() -> Result<Config, String> {
    let p = path().ok_or(NO_CONFIG_DIR)?;
    let raw = match fs::read_to_string(&p) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(dir) = p.parent() {
                let _ = fs::create_dir_all(dir);
                let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
            }
            // The example carries no secret, but the file it becomes holds
            // keys in some setups: owner-only from the first byte.
            let created = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&p)
                .and_then(|mut file| file.write_all(format!("{EXAMPLE}\n").as_bytes()));
            return match created {
                Ok(()) => Err(format!(
                    "created default config at {}\nedit it and run again",
                    p.display()
                )),
                Err(e) => Err(format!(
                    "no config at {} ({e})\ncreate it with:\n{EXAMPLE}",
                    p.display()
                )),
            };
        }
        Err(e) => return Err(format!("cannot read {}: {e}", p.display())),
    };

    if let Some(key) = duplicate_key(&raw) {
        return Err(format!(
            "{}: duplicate key \"{key}\" (the last one would win silently)",
            p.display()
        ));
    }
    let v: Value =
        serde_json::from_str(&raw).map_err(|e| format!("invalid JSON in {}: {e}", p.display()))?;
    parse_value(&v).map_err(|e| format!("{}: {e}", p.display()))
}

fn parse_skills(v: &Value) -> Result<Vec<PathBuf>, String> {
    match v.get("skills") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(entries)) => {
            let mut paths = Vec::new();
            for entry in entries {
                let raw = entry
                    .as_str()
                    .ok_or_else(|| "\"skills\" must be an array of paths".to_string())?;
                if !raw.is_empty() {
                    paths.push(resolve_path(raw));
                }
            }
            Ok(paths)
        }
        Some(_) => Err("\"skills\" must be an array of paths".into()),
    }
}

/// Names, not paths: each is looked up on `PATH` like the built-in list, so a
/// `/` or a blank could only ever resolve to something other than it says.
fn parse_explore_commands(v: &Value) -> Result<Vec<String>, String> {
    let shape = "\"explore_commands\" must be an array of program names";
    match v.get("explore_commands") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(entries)) => entries
            .iter()
            .map(|entry| {
                let name = entry.as_str().ok_or_else(|| shape.to_string())?;
                if name.is_empty()
                    || name.contains('/')
                    || name.chars().any(|c| c.is_whitespace() || c.is_control())
                {
                    return Err(format!(
                        "\"explore_commands\": {name:?} is not a program name: it is looked \
                         up on PATH, so it cannot be empty, contain '/', or carry whitespace"
                    ));
                }
                Ok(name.to_string())
            })
            .collect(),
        Some(_) => Err(shape.into()),
    }
}

fn parse_notify(v: &Value) -> Result<Option<Notify>, String> {
    let Some(map) = optional_section(&v["notify"], &["via", "after"], "\"notify\": ")? else {
        return Ok(None);
    };
    let via = match map.get("via").and_then(Value::as_str) {
        Some("bell") => Via::Bell,
        Some("osc9") => Via::Osc9,
        Some("osc777") => Via::Osc777,
        _ => return Err("\"notify.via\" must be \"bell\", \"osc9\" or \"osc777\"".into()),
    };
    let after = match map.get("after") {
        None | Some(Value::Null) => NOTIFY_AFTER,
        Some(seconds) => seconds
            .as_u64()
            .ok_or_else(|| "\"notify.after\" must be whole seconds, 0 or more".to_string())?,
    };
    Ok(Some(Notify {
        via,
        after: Duration::from_secs(after),
    }))
}

/// The first key that appears twice in one JSON object, if any: `serde_json`
/// keeps the last and says nothing, so a strict load checks the raw text.
pub(crate) fn duplicate_key(raw: &str) -> Option<String> {
    let chars: Vec<char> = raw.chars().collect();
    let mut at = 0;
    let mut dup = None;
    scan_json(&chars, &mut at, 0, &mut dup);
    dup
}

fn skip_ws(c: &[char], at: &mut usize) {
    while c
        .get(*at)
        .is_some_and(|ch| matches!(ch, ' ' | '\t' | '\n' | '\r'))
    {
        *at += 1;
    }
}

fn scan_string(c: &[char], at: &mut usize) -> String {
    *at += 1; // the opening quote
    let mut out = String::new();
    while let Some(&ch) = c.get(*at) {
        *at += 1;
        match ch {
            '"' => break,
            '\\' => {
                let Some(&next) = c.get(*at) else { break };
                *at += 1;
                match next {
                    'u' => {
                        let mut code = String::new();
                        for _ in 0..4 {
                            if let Some(&h) = c.get(*at) {
                                code.push(h);
                                *at += 1;
                            }
                        }
                        if let Some(ch) =
                            u32::from_str_radix(&code, 16).ok().and_then(char::from_u32)
                        {
                            out.push(ch);
                        }
                    }
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn scan_json(c: &[char], at: &mut usize, depth: usize, dup: &mut Option<String>) {
    // A hostile nesting depth stops the scan: serde will refuse the file on
    // its own recursion limit.
    if depth > 64 {
        return;
    }
    skip_ws(c, at);
    match c.get(*at) {
        Some('{') => {
            *at += 1;
            let mut keys: Vec<String> = Vec::new();
            loop {
                skip_ws(c, at);
                match c.get(*at) {
                    Some('}') => {
                        *at += 1;
                        break;
                    }
                    Some(',') => {
                        *at += 1;
                    }
                    Some('"') => {
                        let key = scan_string(c, at);
                        skip_ws(c, at);
                        if c.get(*at) == Some(&':') {
                            *at += 1;
                        }
                        if keys.contains(&key) {
                            if dup.is_none() {
                                *dup = Some(key.clone());
                            }
                        } else {
                            keys.push(key);
                        }
                        scan_json(c, at, depth + 1, dup);
                    }
                    _ => break,
                }
            }
        }
        Some('[') => {
            *at += 1;
            loop {
                skip_ws(c, at);
                match c.get(*at) {
                    Some(']') => {
                        *at += 1;
                        break;
                    }
                    Some(',') => {
                        *at += 1;
                    }
                    None => break,
                    _ => scan_json(c, at, depth + 1, dup),
                }
            }
        }
        Some('"') => {
            scan_string(c, at);
        }
        Some(_) => {
            while let Some(&ch) = c.get(*at) {
                if matches!(ch, ',' | '}' | ']' | ' ' | '\n' | '\r' | '\t') {
                    break;
                }
                *at += 1;
            }
        }
        None => {}
    }
}

fn parse_value(v: &Value) -> Result<Config, String> {
    let _ = take_unknown();
    no_literal_key(v, "")?;
    section(v, TOP_KEYS, "")?;
    let top_url = string_field(v.get("base_url"), "base_url", "")?;
    let configured = object(&v["providers"], "\"providers\": ")?;

    let mut providers = Vec::new();
    match (configured, top_url) {
        (Some(_), Some(_)) => {
            return Err(
                "\"providers\" and a top-level \"base_url\" are two ways to say the same \
                 thing; keep one"
                    .into(),
            )
        }
        (Some(map), None) => {
            for (name, entry) in map {
                providers.push(parse_provider(name, entry)?);
            }
        }
        (None, Some(base_url)) => providers.push(ProviderConfig {
            name: "local".to_string(),
            base_url: base_url.trim_end_matches('/').to_string(),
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
        }),
        (None, None) => return Err("need \"providers\" or \"base_url\"".into()),
    }

    if providers.is_empty() {
        return Err("no providers configured".into());
    }

    // An unset key is not an error: search falls back to DuckDuckGo.
    let mut brave_key = None;
    let brave = optional_section(&v["search"], &["brave"], "\"search\": ")?;
    if let Some(brave) = brave
        .map(|search| &search["brave"])
        .filter(|v| !v.is_null())
    {
        no_literal_key(brave, "\"search.brave\": ")?;
        let brave = section(brave, &["api_key_env"], "\"search.brave\": ")?;
        if let Some(var) = string_field(brave.get("api_key_env"), "api_key_env", "")? {
            brave_key = env::var(&var).ok().filter(|key| !key.is_empty());
        }
    }

    let thinking = match object(&v["thinking"], "\"thinking\": ")? {
        Some(map) => {
            let mut pairs = Vec::new();
            for (spec, level) in map {
                let Some(level) = level.as_str() else {
                    return Err(format!(
                        "\"thinking.{spec}\" must name a level, like \"high\""
                    ));
                };
                pairs.push((spec.clone(), level.to_string()));
            }
            pairs
        }
        None => Vec::new(),
    };

    Ok(Config {
        providers,
        model: string_field(v.get("model"), "model", "")?,
        explore_by_default: bool_field(v.get("explore_by_default"), "explore_by_default", "")?
            .unwrap_or(true),
        explore_commands: parse_explore_commands(v)?,
        search: Search { brave_key },
        thinking,
        system: string_field(v.get("system"), "system", "")?,
        agents: string_field(v.get("agents"), "agents", "")?.map(|raw| resolve_path(&raw)),
        skills: parse_skills(v)?,
        notify: parse_notify(v)?,
        unknown: take_unknown(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hosted_presets_are_the_example_entries_and_parse() {
        for (name, _) in PRESETS {
            match preset(name) {
                Some(entry) => {
                    assert!(is_preset(name));
                    parse_provider(name, &entry).expect("a preset parses");
                }
                None => assert_eq!(*name, COMPATIBLE),
            }
        }
        assert!(!is_preset(COMPATIBLE));
        assert_eq!(PRESETS[0].0, COMPATIBLE, "the typed endpoint comes first");
    }

    #[test]
    fn setup_adds_renames_and_removes_without_losing_other_keys() {
        let mut doc = serde_json::json!({"providers": {}});
        let local = Endpoint {
            name: "local".into(),
            base_url: "http://llm.local:8000/v1".into(),
            api_key_env: String::new(),
            models_url: String::new(),
        };
        let pc = put(&mut doc, None, "local", local.entry(None)).unwrap();
        assert_eq!(pc.base_url, "http://llm.local:8000/v1");
        assert_eq!(
            doc["providers"]["local"],
            serde_json::json!({"base_url": "http://llm.local:8000/v1"})
        );
        // A second entry under the same name is refused.
        let err = put(&mut doc, None, "local", local.entry(None))
            .err()
            .unwrap();
        assert!(err.contains("already exists"), "{err}");
        // An edit keeps what setup does not ask for, renames, and unsets blanks.
        doc["providers"]["local"]["max_tokens"] = serde_json::json!(4096);
        doc["providers"]["local"]["models_url"] = serde_json::json!("http://x/models");
        let old = doc["providers"]["local"].clone();
        let mut edited = Endpoint::of("local", &old);
        assert_eq!(edited.models_url, "http://x/models");
        edited.name = "box".into();
        edited.models_url.clear();
        edited.api_key_env = "BOX_KEY".into();
        put(&mut doc, Some("local"), "box", edited.entry(Some(&old))).unwrap();
        assert!(doc["providers"].get("local").is_none());
        assert_eq!(
            doc["providers"]["box"],
            serde_json::json!({"base_url": "http://llm.local:8000/v1", "api_key_env": "BOX_KEY", "max_tokens": 4096})
        );
        // An entry that would not load is never put.
        let bad = Endpoint {
            name: "a/b".into(),
            ..Endpoint::of("x", &old)
        };
        assert!(put(&mut doc, None, "a/b", bad.entry(None)).is_err());
        assert!(put(&mut doc, None, "nourl", serde_json::json!({})).is_err());
        remove(&mut doc, "box").unwrap();
        assert!(remove(&mut doc, "box").is_err());
        assert_eq!(doc["providers"], serde_json::json!({}));
    }

    #[test]
    fn setup_refuses_a_file_with_a_top_level_base_url() {
        let mut doc = serde_json::json!({"base_url": "http://x/v1"});
        let err = put(
            &mut doc,
            None,
            "p",
            serde_json::json!({"base_url": "http://p"}),
        )
        .err()
        .unwrap();
        assert!(err.contains("top-level"), "{err}");
    }

    #[test]
    fn example_config_parses() {
        let v: Value = serde_json::from_str(EXAMPLE).unwrap();
        let cfg = parse_value(&v).unwrap();
        assert!(cfg.providers.len() >= 2);
        assert_eq!(
            cfg.model, None,
            "no seed: the first model a provider lists wins"
        );
        assert!(cfg.explore_by_default);
        assert!(cfg
            .providers
            .iter()
            .any(|p| p.session_header.as_deref() == Some("x-opencode-session")));
    }

    #[test]
    fn skills_paths_parse_and_validate() {
        let cfg = parse_value(&serde_json::json!({
            "base_url": "http://p",
            "skills": ["~/skills", "extra", ""]
        }))
        .unwrap();
        assert_eq!(cfg.skills.len(), 2);
        assert!(cfg.skills[0].ends_with("skills"));
        assert!(cfg.skills[1].ends_with("extra"));
        assert!(parse_value(&serde_json::json!({
            "base_url": "http://p",
            "skills": [1]
        }))
        .is_err());
        assert!(parse_value(&serde_json::json!({
            "base_url": "http://p",
            "skills": "~/skills"
        }))
        .is_err());
        let cfg = parse_value(&serde_json::json!({ "base_url": "http://p" })).unwrap();
        assert!(cfg.skills.is_empty());
    }

    #[test]
    fn explore_commands_are_program_names() {
        let cfg = parse_value(&serde_json::json!({
            "base_url": "http://p",
            "explore_commands": ["make", "docker"]
        }))
        .unwrap();
        assert_eq!(cfg.explore_commands, ["make", "docker"]);
        let cfg = parse_value(&serde_json::json!({ "base_url": "http://p" })).unwrap();
        assert!(cfg.explore_commands.is_empty());
        for bad in [
            serde_json::json!("make"),
            serde_json::json!([1]),
            serde_json::json!([""]),
            serde_json::json!(["/usr/bin/make"]),
            serde_json::json!(["make -j"]),
        ] {
            assert!(parse_value(&serde_json::json!({
                "base_url": "http://p",
                "explore_commands": bad
            }))
            .is_err());
        }
    }

    #[test]
    fn a_provider_name_has_to_fit_a_spec() {
        for bad in ["", "a/b", "a b", "a\tb", " a"] {
            let err = parse_provider(bad, &serde_json::json!({ "base_url": "http://p" }))
                .err()
                .unwrap_or_else(|| panic!("{bad:?} was accepted"));
            assert!(err.contains("not usable"), "{bad:?}: {err}");
        }
        for good in ["local", "opencode-go", "a.b_c-d", "1"] {
            assert!(
                parse_provider(good, &serde_json::json!({ "base_url": "http://p" })).is_ok(),
                "{good:?}"
            );
        }
    }

    #[test]
    fn top_level_base_url_makes_local_provider() {
        let cfg = parse_value(&serde_json::json!({
            "base_url": "http://local:8000/v1/",
            "explore_by_default": false,
            "system": "be brief"
        }))
        .unwrap();
        assert_eq!(cfg.providers.len(), 1);
        assert_eq!(cfg.providers[0].name, "local");
        assert_eq!(cfg.providers[0].base_url, "http://local:8000/v1");
        assert!(!cfg.explore_by_default);
        assert_eq!(cfg.system.as_deref(), Some("be brief"));
    }

    #[test]
    fn config_rejects_missing_provider_keys() {
        assert!(parse_value(&serde_json::json!({})).is_err());
        assert!(parse_value(&serde_json::json!({
            "providers": {"p": {}}
        }))
        .is_err());
    }

    /// The request-shaping keys pi sends as compat flags are config here: a
    /// ceiling and the field it travels in, the cache-routing session field,
    /// and retention.
    #[test]
    fn a_provider_can_shape_its_requests() {
        let cfg = parse_value(&serde_json::json!({
            "providers": {"p": {
                "base_url": "http://p",
                "session_field": "prompt_cache_key",
                "max_tokens": 4096,
                "max_tokens_field": "max_completion_tokens",
                "store": false
            }}
        }))
        .unwrap();
        let provider = &cfg.providers[0];
        assert_eq!(provider.session_field.as_deref(), Some("prompt_cache_key"));
        assert_eq!(provider.max_tokens, Some(4096));
        assert_eq!(
            provider.max_tokens_field.as_deref(),
            Some("max_completion_tokens")
        );
        assert_eq!(provider.store, Some(false));
        // `0` is no ceiling, and absent is the default.
        let cfg = parse_value(&serde_json::json!({
            "providers": {"p": {"base_url": "http://p", "max_tokens": 0}}
        }))
        .unwrap();
        assert_eq!(cfg.providers[0].max_tokens, Some(0));
        let cfg = parse_value(&serde_json::json!({
            "providers": {"p": {"base_url": "http://p"}}
        }))
        .unwrap();
        assert!(cfg.providers[0].max_tokens.is_none());
        // A wrong type is the file's mistake, as everywhere else.
        assert!(parse_value(&serde_json::json!({
            "providers": {"p": {"base_url": "http://p", "max_tokens": "big"}}
        }))
        .is_err());
        assert!(parse_value(&serde_json::json!({
            "providers": {"p": {"base_url": "http://p", "store": "no"}}
        }))
        .is_err());
        assert!(parse_value(&serde_json::json!({
            "providers": {"p": {"base_url": "http://p", "session_field": 5}}
        }))
        .is_err());
    }

    /// A key the file does not define changes nothing, and is named for the
    /// startup line: a typo is never silent and never fatal.
    #[test]
    fn retention_and_stream_usage_are_provider_keys() {
        let cfg = parse_value(&serde_json::json!({
            "providers": {"p": {
                "base_url": "http://p",
                "prompt_cache_retention": "24h",
                "stream_usage": false
            }}
        }))
        .unwrap();
        let provider = &cfg.providers[0];
        assert_eq!(provider.prompt_cache_retention.as_deref(), Some("24h"));
        assert_eq!(provider.stream_usage, Some(false));
        assert!(parse_value(&serde_json::json!({
            "providers": {"p": {"base_url": "http://p", "stream_usage": "no"}}
        }))
        .is_err());
    }

    #[test]
    fn a_duplicate_provider_key_is_refused_and_a_null_brave_is_unset() {
        let raw =
            r#"{"providers":{"ds":{"base_url":"http://a/v1"},"ds":{"base_url":"http://b/v1"}}}"#;
        assert_eq!(duplicate_key(raw).as_deref(), Some("ds"));
        // Nested and escaped keys count too.
        assert_eq!(
            duplicate_key(r#"{"a":{"x":1,"x":2}}"#).as_deref(),
            Some("x")
        );
        assert_eq!(duplicate_key(r#"{"a":1,"b":[{"c":1}]}"#), None);
        // `"brave": null` is "no Brave", like every other null in the file.
        assert!(parse_value(&serde_json::json!({
            "providers": {"p": {"base_url": "http://p"}},
            "search": {"brave": null}
        }))
        .is_ok());
    }

    #[test]
    fn a_relative_or_missing_home_has_no_config_path() {
        testenv::home("config-no-home", |_| {
            testenv::remove_var("XDG_CONFIG_HOME");
            testenv::set_var("HOME", "rel");
            assert!(path().is_none(), "a relative HOME is no answer");
            assert!(unkept().is_some());
            assert!(load().is_err());
            assert!(save(&serde_json::json!({})).is_err());
        });
    }

    #[test]
    fn a_thinking_level_may_not_set_the_requests_own_fields() {
        let value = serde_json::json!({"providers":{"p":{"base_url":"http://h","thinking":{
            "high":{"reasoning_effort":"high","stream":false}
        }}}});
        let err = parse_value(&value).err().unwrap();
        assert!(
            err.contains("thinking.high") && err.contains("\"stream\""),
            "{err}"
        );
    }

    #[test]
    fn a_key_the_file_does_not_define_is_ignored_and_named() {
        let cfg = parse_value(&serde_json::json!({
            "base_url": "http://p",
            "agent": "~/AGENTS.md"
        }))
        .unwrap();
        assert_eq!(cfg.unknown.len(), 1, "{:?}", cfg.unknown);
        assert!(
            cfg.unknown[0].contains("unknown key \"agent\""),
            "{:?}",
            cfg.unknown
        );
        assert!(
            cfg.unknown[0].contains("agents"),
            "the message names the keys: {:?}",
            cfg.unknown
        );
        // The known key beside it still parses, and the typo left nothing set.
        assert!(cfg.agents.is_none());

        let cfg = parse_value(&serde_json::json!({
            "providers": {"p": {"base_url": "http://p", "api_key_envr": "K"}}
        }))
        .unwrap();
        assert_eq!(cfg.unknown.len(), 1);
        assert!(
            cfg.unknown[0].contains("provider \"p\""),
            "{:?}",
            cfg.unknown
        );
        assert!(
            cfg.unknown[0].contains("unknown key \"api_key_envr\""),
            "{:?}",
            cfg.unknown
        );
        assert!(cfg.providers[0].api_key_env.is_none());

        // Nested sections say it the same way, and the parse still lands.
        for nested in [
            serde_json::json!({"base_url": "http://p", "search": {"brave": {}, "googel": {}}}),
            serde_json::json!({"base_url": "http://p", "search": {"brave": {"token": "x"}}}),
            serde_json::json!({"base_url": "http://p", "notify": {"via": "bell", "when": 1}}),
        ] {
            let cfg = parse_value(&nested).unwrap();
            assert!(
                cfg.unknown.iter().any(|line| line.contains("unknown key")),
                "{:?}",
                cfg.unknown
            );
        }

        // A file with nothing unknown in it reports nothing.
        let cfg = parse_value(&serde_json::json!({
            "providers": {"p": {"base_url": "http://p", "max_tokens": 5}}
        }))
        .unwrap();
        assert!(cfg.unknown.is_empty(), "{:?}", cfg.unknown);

        // `providers` and the top-level shorthand are one thing said twice.
        assert!(parse_value(&serde_json::json!({
            "providers": {"p": {"base_url": "http://p"}},
            "base_url": "http://q"
        }))
        .is_err());

        // A literal secret keeps its own message, even next to `providers`.
        let err = parse_value(&serde_json::json!({
            "providers": {"p": {"base_url": "http://p"}},
            "api_key": "secret"
        }))
        .err()
        .unwrap();
        assert!(err.contains("not supported"), "{err}");
    }

    /// A known key of the wrong type is the file's mistake too, and `null`
    /// stays "unset".
    #[test]
    fn a_known_key_of_the_wrong_type_is_an_error() {
        for bad in [
            serde_json::json!({"base_url": "http://p", "explore_by_default": "false"}),
            serde_json::json!({"base_url": "http://p", "model": 5}),
            serde_json::json!({"base_url": "http://p", "system": ["s"]}),
            serde_json::json!({"base_url": "http://p", "agents": ["a"]}),
            serde_json::json!({"base_url": "http://p", "thinking": {"p/m": 5}}),
            serde_json::json!({"base_url": "http://p", "search": "brave"}),
            serde_json::json!({"base_url": 5}),
            serde_json::json!({"providers": "p"}),
            serde_json::json!({"providers": {"p": {"base_url": "http://p",
                                                   "thinking": {"low": "low"}}}}),
        ] {
            assert!(parse_value(&bad).is_err(), "{bad}");
        }
        assert!(parse_value(&serde_json::json!({
            "base_url": "http://p",
            "model": null,
            "system": null,
            "agents": null,
            "skills": null,
            "explore_by_default": null
        }))
        .is_ok());
    }

    #[test]
    fn notify_takes_a_known_escape_and_whole_seconds() {
        let parse = |notify: Value| {
            parse_value(&serde_json::json!({"base_url": "http://p", "notify": notify}))
        };
        let cfg = parse(serde_json::json!({"via": "osc777"})).unwrap();
        assert_eq!(
            cfg.notify,
            Some(Notify {
                via: Via::Osc777,
                after: Duration::from_secs(NOTIFY_AFTER)
            })
        );
        let cfg = parse(serde_json::json!({"via": "bell", "after": 0})).unwrap();
        assert_eq!(
            cfg.notify,
            Some(Notify {
                via: Via::Bell,
                after: Duration::ZERO
            })
        );
        assert_eq!(parse(Value::Null).unwrap().notify, None);
        for bad in [
            serde_json::json!("osc9"),
            serde_json::json!({}),
            serde_json::json!({"via": "osc99"}),
            serde_json::json!({"via": "osc9", "after": -1}),
            serde_json::json!({"via": "osc9", "after": 1.5}),
            serde_json::json!({"via": "osc9", "after": "15"}),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad}");
        }
        // A misspelt key is ignored and named, not refused: the entry still
        // keeps what it got right, at the default delay.
        let cfg = parse(serde_json::json!({"via": "osc9", "afer": 15})).unwrap();
        assert_eq!(
            cfg.notify,
            Some(Notify {
                via: Via::Osc9,
                after: Duration::from_secs(NOTIFY_AFTER)
            })
        );
        assert!(
            cfg.unknown.iter().any(|line| line.contains("\"afer\"")),
            "{:?}",
            cfg.unknown
        );
    }

    #[test]
    fn provider_level_and_key_helpers() {
        crate::state::testenv::set_var("AXE_TEST_PROVIDER_KEY", "secret");
        let provider = ProviderConfig {
            name: "p".into(),
            base_url: "http://p".into(),
            api_key_env: Some("AXE_TEST_PROVIDER_KEY".into()),
            models_url: None,
            session_header: None,
            session_field: None,
            max_tokens: None,
            max_tokens_field: None,
            store: None,
            prompt_cache_retention: None,
            stream_usage: None,
            thinking: vec![
                ("off".into(), serde_json::json!({})),
                ("high".into(), serde_json::json!({"effort":"high"})),
            ],
        };
        assert_eq!(provider.resolved_key().as_deref(), Some("secret"));
        assert_eq!(
            provider.thinking_body(Some("high")),
            Some(serde_json::json!({"effort":"high"}))
        );
        assert_eq!(provider.thinking_body(Some("off")), None);
        assert_eq!(provider.thinking_body(Some("missing")), None);
        crate::state::testenv::remove_var("AXE_TEST_PROVIDER_KEY");
        assert_eq!(provider.resolved_key(), None);
    }

    #[test]
    fn literal_api_keys_are_rejected() {
        assert!(parse_value(&serde_json::json!({
            "providers": {"p": {"base_url": "http://p", "api_key": "secret"}}
        }))
        .is_err());
        assert!(parse_value(&serde_json::json!({
            "providers": {"p": {"base_url": "http://p"}},
            "search": {"brave": {"api_key": "secret"}}
        }))
        .is_err());
        assert!(parse_value(&serde_json::json!({
            "base_url": "http://p",
            "api_key": "secret"
        }))
        .is_err());
    }

    #[test]
    fn agents_are_read_and_found_upwards() {
        let dir = std::env::temp_dir().join(format!("axe-test-agents-{}", std::process::id()));
        let nested = dir.join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(dir.join("AGENTS.md"), "rules").unwrap();
        let mut quiet = Vec::new();
        assert_eq!(
            read_agents(&dir.join("AGENTS.md"), &mut quiet).as_deref(),
            Some("rules")
        );
        // Without a repository only the working directory is searched.
        assert!(find_agents(&nested).is_none());
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        assert!(find_agents(&nested).unwrap().ends_with("AGENTS.md"));
        // A symlinked AGENTS.md is not followed.
        let real = dir.join("real.md");
        std::fs::write(&real, "outside").unwrap();
        let linked = dir.join("a/b/AGENTS.md");
        std::os::unix::fs::symlink(&real, &linked).unwrap();
        assert!(find_agents(&dir.join("a/b")).unwrap().is_file());
        assert_eq!(
            find_agents(&dir.join("a/b")).unwrap(),
            dir.join("AGENTS.md")
        );
        assert!(quiet.is_empty(), "{quiet:?}");
        assert!(read_agents(&dir.join("missing.md"), &mut quiet).is_none());

        // Over the cap the model is told where the text stops, inside the cap.
        let long = dir.join("long.md");
        std::fs::write(&long, "x".repeat(AGENTS_LIMIT + 10)).unwrap();
        let mut quiet = Vec::new();
        let capped = read_agents(&long, &mut quiet).unwrap();
        assert!(quiet.iter().any(|w| w.contains("truncated")), "{quiet:?}");
        assert!(capped.len() <= AGENTS_LIMIT, "{}", capped.len());
        assert!(
            capped.ends_with("...[instructions truncated at 48 KiB]...\n"),
            "{}",
            capped.chars().rev().take(40).collect::<String>()
        );
        // Exactly at the cap is not truncated.
        let edge = dir.join("edge.md");
        std::fs::write(&edge, "y".repeat(AGENTS_LIMIT)).unwrap();
        let kept = read_agents(&edge, &mut quiet).unwrap();
        assert_eq!(kept.len(), AGENTS_LIMIT);
        assert!(!kept.contains("truncated"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    use crate::state::testenv;

    #[test]
    fn the_first_run_writes_the_example_and_says_so() {
        testenv::home("config-first-run", |_home| {
            let err = load().err().unwrap();
            assert!(err.contains("created default config"), "{err}");
            let file = path().unwrap();
            let text = std::fs::read_to_string(&file).unwrap();
            assert!(text.contains("\"providers\""), "the example is the file");
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "it can hold keys, so only its owner reads it");
            // The example parses, so the next run is a config like any other.
            let cfg = load().unwrap();
            assert!(cfg.providers.len() >= 2);
        });
    }

    #[test]
    fn a_broken_config_names_itself() {
        testenv::home("config-broken", |_home| {
            let file = path().unwrap();
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "{ nope").unwrap();
            let err = load().err().unwrap();
            assert!(err.contains("invalid JSON"), "{err}");
            assert!(err.contains("config.json"), "{err}");

            std::fs::write(&file, r#"{"providers": {"p": {}}}"#).unwrap();
            let err = load().err().unwrap();
            assert!(err.contains("missing \"base_url\""), "{err}");
        });
    }

    #[test]
    fn paths_expand_and_follow_the_config_file() {
        testenv::home("config-paths", |home| {
            assert_eq!(resolve_path("~"), home);
            assert_eq!(resolve_path("~/skills"), home.join("skills"));
            let abs = Path::new("/opt/skills");
            assert_eq!(resolve_path("/opt/skills"), abs);
            let cfg = parse_value(&serde_json::json!({
                "base_url": "http://p",
                "skills": ["relative"],
                "agents": "~/AGENTS.md"
            }))
            .unwrap();
            assert_eq!(
                cfg.skills[0],
                path().unwrap().parent().unwrap().join("relative"),
                "a relative path is relative to the config file"
            );
            assert_eq!(
                cfg.agents.as_deref(),
                Some(home.join("AGENTS.md").as_path())
            );
        });
    }

    #[test]
    fn an_agents_file_is_skipped_when_empty_or_cut_when_huge() {
        let dir = testenv::dir("config-agents");
        let empty = dir.join("empty.md");
        std::fs::write(&empty, " \n\n ").unwrap();
        assert!(
            read_agents(&empty, &mut Vec::new()).is_none(),
            "whitespace is no instructions"
        );

        let big = dir.join("big.md");
        std::fs::write(&big, "é".repeat(AGENTS_LIMIT / 2 + 10)).unwrap();
        let text = read_agents(&big, &mut Vec::new()).expect("truncated, not dropped");
        assert!(text.len() <= AGENTS_LIMIT, "{}", text.len());
        // The cap keeps the marker inside it, so the model reads where it stops
        // and the cut still lands on a char boundary.
        let (body, marker) = text.split_at(text.find("\n...[instructions").unwrap_or(text.len()));
        assert!(body.chars().all(|c| c == 'é'), "cut on a char boundary");
        assert!(
            marker.ends_with("...\n") && marker.contains("truncated at 48 KiB"),
            "{marker:?}"
        );

        let unreadable = dir.join("unreadable.md");
        std::fs::write(&unreadable, "secret").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(read_agents(&unreadable, &mut Vec::new()).is_none());
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o600)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
