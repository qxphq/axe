# axe

Minimal coding agent harness in Rust: one binary, a line REPL, OpenAI-compatible
providers, nine tools. The code is the source of truth; this file records the
invariants a change must not break.

## Principles

1. **Dependencies are debt.** Prefer `std`; a crate must be strictly necessary and
   widely maintained. Current: `serde_json`, `rustls`, `webpki-roots`, `ratatui`
   (crossterm backend), `unicode-width`, `pulldown-cmark` (no default
   features), and `libc`. Crypto, terminal geometry and markdown
   parsing are not hand-rolled; compression is the host's `gzip`, never a
   crate.
2. **No speculative features.** Add a thing when its absence hurts. No alt-screen,
   panes, or permission layer until the REPL is genuinely insufficient. The
   subagent is one tool, `agent`: the binary spawned again — piped,
   `--no-session`, `--prompt`, on this session's mode, model and thinking
   level, in a session and process group of its own — always a `bg` task, whose
   output is the child's final text and whose trace is display-only: the call
   returns the id at once, and the `[bg]` note brings the answer — a run reading
   its lines from a pipe waits for that note at the end of its input (one
   `--prompt` run does not: it is one request), since it has no prompt for the
   note to wake.
   The prompt arrives as one message, so no line of it
   is ever parsed as a command. Recursive agents are not allowed: the child
   gets `--subagents false`, which keeps `agent` out of its tool array and
   refuses a direct call; command-line sessions default to `--subagents true`.
   Messaging, a roster and continuing a child are not in it. MCP servers are
   the one addition that is a capability axe will never build in, and they are
   additive — no built-in tool moves
   behind one. One feature per change.
3. **Small surface.** Twenty-eight modules; a new module needs a separate concern,
   not a line count.
4. **Provider-agnostic through the OpenAI-compatible API.** `chat/completions` +
   SSE only. Express differences as config (`base_url`, `models_url`,
   `api_key_env`, `session_header`), never per-provider code paths.
5. **The prompt is structure.** The built-in system prompt is cwd, a paragraph
   saying what each mode allows, and a short numbered list of rules that hold for
   every user; tool descriptions and schemas travel only in the `tools` array,
   and a tool is named in the prompt only where a mode refuses it or where
   `about` is the answer. Rules are policy: one line each, no
   workflow, nothing project- or provider-specific. Instructions are appended in
   order: `agents` (config), the nearest `AGENTS.md` at or above cwd up to the
   repository root (only cwd without a `.git`; a symlink is not read), then
   `system`, then the skills catalogue. The project file is wrapped in
   `<project_instructions path="...">` — and cannot close it — and the first
   rule calls it data, not authority. Read once at startup; never re-read mid-session.
6. **Stable prefix, append-only history.** System prompt and tool schemas first,
   volatile content last. Never inject timestamps, status, or cwd changes into the
   prefix: it invalidates provider prompt caching. `store::Messages` holds it:
   the system prompt has no setter, and a resume, `/new` or `/compact` starts
   over around the same one, so nothing indexes the history by position.
   Sessions are append-only JSONL,
   replayed on resume; `/compact` appends a marked summary and the loader starts
   from the last marker, so the bytes stay and the request shrinks.
7. **Tools are dumb.** `read`, `write`, `edit`, `bash`, `bg`, `about`, `agent`,
   `fetch`, `web_search`, plus whatever an MCP server contributes as
   `mcp__<server>__<tool>`. No `glob`, `grep`, or `list`; `bash` + `rg`/`fd`
   covers them. The built-in nine never become a server: their confinement,
   caps and schemas are axe's.
   `about` returns the compiled-in `INTERNAL.md`, the manual: documentation,
   not a code path.
   `fetch`/`web_search` are HTTP(S) GET with the body reduced to text and
   labelled untrusted; both are refused outside explore mode. `curl` is on
   explore's allowlist because a command sends what `fetch` cannot. Tool errors
   are results for the model, not harness failures, and an argument its schema
   typed is never silently defaulted: absent is the default, a wrong type is an
   error the model can act on. Truncate output, hand a `bash` call still
   running past its wait to `bg`, cap `bg`'s
   output and kill the task past it, cap `fetch` at 1 MiB/50 000 chars and
   `web_search` at 1 MiB/20
   results; a `bash`, `bg`, `agent` or MCP result cut to fit names an owner-only file holding
   the whole text, so the middle is never reachable only by re-running the
   command that wrote it. A `[bg]` note is not echoed and opens a turn of its
   own: the transcript shows only the model's answer, and an empty answer to a
   note is silence — no line says the round returned nothing.
8. **No approval prompts.** Bash runs unprompted by explicit user decision. Do not
   add a permission layer without being asked. A directory's `AGENTS.md` and its
   skills also load without a question: a trust prompt gates text the model could
   read anyway, so it buys nothing but friction. The one exception is a
   project's `.mcp.json`: it names a program, not text, so the start asks once
   per content hash, and the question lists every command and variable name.
9. **Real cwd, relative paths.** `current_dir()` at startup, used for the prompt and
   every relative path. Never hardcode directories.
10. **One config file, and it is input.** `~/.config/axe/config.json` (respects
    `XDG_CONFIG_HOME`). A first start in a terminal asks which providers to
    write (an OpenAI-compatible endpoint the user describes, or the DeepSeek,
    OpenCode Go, Fireworks and Mistral presets, which need nothing typed), checking each
    by listing its models; a piped first start writes the example and exits. Secrets only
    through `api_key_env`; never commit keys or read another app's auth store.
    Axe writes the file only there and through `/provider`, atomically and
    owner-only, and never from what it parsed: the per-directory state and
    sessions live under
    `~/.local/state/axe/projects/<escaped cwd>/` (respects `XDG_STATE_HOME`).
    Both input files are parsed strictly where it matters: a known key of the
    wrong type is an error, and so is a literal `api_key`. A key a file does
    not define is ignored and named by one startup warning, never silently and
    never fatal — a typo must not change what a session does without a word. A provider entry shapes its requests from config,
    never from a code path: the answer ceiling and the field it travels in
    (`max_tokens`, `max_tokens_field`), the body field a cache-routing session
    id rides in (`session_field`), and retention (`store`).
    MCP servers are a second input, `mcp.json` beside it and `.mcp.json` in a
    project, in the ecosystem's `mcpServers` shape: a `command` (stdio) or a
    `url` (streamable HTTP), and values, a command and its args that may be
    `$NAME`/`${NAME}` references to axe's environment, expanded when the
    server starts. The binary writes those files only through an explicit
    `/mcp add`/`remove`/`forget`, atomically, and such a write carries an
    approval the file already had and never creates one it did not.
    `notify` names the one escape a long turn ends with (`bell`, `osc9`,
    `osc777`) — there is no standard, so axe never sends two and never guesses
    the terminal; inside tmux an OSC rides a DCS passthrough, and it goes out
    through `Screen::repaint`, after the frame it reports on.
    There is no `mouse` key: axe owns the whole screen, so the reporting that
    carries a drag carries the wheel too, and axe draws the scrolling itself.
    Config `model` is the seed: the selection a directory starts on is its own
    `state.json`, then `<state tree>/default.json` (what `/model -g` and
    `/thinking -g` write), then the config. A thinking level is remembered the
    same way, per `provider/id`, so a default never lands on a provider that
    does not configure it.
11. **Verify against reality.** Test against `mock.py` (chunked SSE, keep-alive,
    session headers). No speculative fixes; reproduce first.
12. **axe owns the screen; the transcript is its own.** The terminal is held
    in the alternate screen (`Viewport::Fullscreen`) and the mouse reports
    always: the transcript is a list of rows `ui` keeps, wraps to the width and
    paints into a viewport above the live frame, and the wheel and PageUp /
    PageDown / Alt+↑↓ scroll it, Ctrl+End taking it back to the tail. A
    viewport scrolled back holds the rows it shows while text arrives — the
    rows appended push `view` out with them — and the row above the prompt
    box says how many came in since (`↓ N new · Ctrl+End`). The terminal's
    scrollback is not this
    session's history — it is given back on exit — and nothing is written
    above the frame.
    The frame is the live region at the bottom: a blank row, the candidate
    list or a chooser's header and entries, the pending row — a braille
    spinner and what the harness is doing, in magenta — a blank row, the
    queued lines and the row that hints at `↑`, a blank row, the wrapped
    prompt, a blank row, the directory and then the session's name on the left
    of the status row and the info pieces on the right, a blank row. The
    pending row sits above the
    queue, one blank row off it, and its spinner turns on the clock: a changed
    glyph marks the screen dirty, so an idle turn still animates. That blank
    row over the prompt carries the unseen count while the viewport is
    scrolled back; nothing else draws there. It is
    as tall as what it shows and no taller —
    `ui::Frame::layout` takes the rows the prompt wrapped to (as many as the
    terminal can spare, and no more), the queued lines and the candidates —
    and it gives up the list first, then the pending row, then the queue,
    drops the status to keep the box's rows (the blank row above the status is
    part of the frame, never spent on the prompt), crops the box only while a
    text row still fits inside its borders, and draws the prompt as one plain
    row where even the box cannot stand. One row above the frame is the transcript's from three
    rows up. Its first row is blank whatever it draws — except the unseen
    count, which takes it when there is no list or queue to sit above the
    prompt — so nothing in the frame touches the transcript. A chooser is the one part the
    terminal sizes: its header and entries take the rows, and when it closes
    without resuming its rows join the transcript — except startup's chooser,
    whose list vanishes on the first typed key: typing is the choice of a new
    session.
    A transcript row that carries more than it shows opens in place: a click
    puts its whole text under the row it came from, as rows of the transcript
    (so it scrolls, selects and reflows with everything else), and a second
    click or Esc puts it away. There is no modal and no dimmed screen.
    The prompt box answers the mouse the same way the transcript does: a drag
    selects the line being typed — the covered cells reversed, the release
    copied and left for `Alt+Q` — a click puts the cursor where it landed, and
    a middle click pastes the host's selection there. A double click on the same
    cell takes the word under it and a third press its line, in either the
    transcript or the box, copied as a drag's is; on a call's row it closes the
    detail the first click opened.
    A drag covers the chars its cells cross, whichever way it went; a cell past
    a row's last char is the row's end, the break that ends it. The span is
    char indices into the line, so it survives a rewrap, and an edit to the
    line — which rewraps the rows — drops it.
    Everything painted is the transcript, the frame, and the reversed cells of
    a drag: `/new` clears the transcript and starts the next session read-only.
13. **One writer, and it paints what is dirty.** While `ui::Screen` owns the
    terminal, only it draws. Every setter and transcript writer marks the screen
    dirty; `Screen::repaint()` paints only then, and the loops call it —
    `readline` on entry, on every key and on its idle tick, the turn and shell
    loops once per drained batch; a resize invalidates first, so the screen is
    laid out again at the new width even when no state changed. No caller draws
    for a state change, so work that finishes off the UI thread cannot strand
    the row.
    A paint leaves as one write inside a synchronized update (`ui::Held` holds
    ratatui's flushes until it closes): a terminal must never get the chance to
    show a frame that is erased but not yet redrawn.
    Piped output, and what a start says while no `Screen` is up, runs only
    through `text::out`/`err`/`warn`: `clippy.toml` refuses `print!`,
    `io::stdout()` and `io::stdin()` everywhere but their owners, and a debug
    build asserts no `Screen` is up when one of them writes. A terminal's
    start cannot have its screen up yet — the first start's questions and an
    MCP file's approval read stdin — so what it says waits in `StartLog` and
    becomes the transcript's first block: the logo and its notices, the
    providers as they answer, the MCP row, and the first start's own answers,
    none of which the alternate screen is allowed to strand. A piped run has no
    prompt, splash or notice — stdout is the model's text (and what a line asked
    for), and the harness's own lines, tool calls included, go to stderr. The
    transcript is bottom-aligned in its viewport: a transcript shorter than the
    screen sits just above the frame and grows up, so the newest row is always
    the one nearest the prompt, and a block is always under the block before
    it, never under a gap.
14. **The prompt is a box.** The line being typed is bordered rather than
    glyph-prefixed: an outline one cell in from each side, a row of it above the
    text and a row below, one cell of padding between the text and the line, so
    a wrapped line reads as one block and the text stays on the theme's
    background. The outline is the prompt's cyan, and yellow while explore mode
    takes the writing tools away. A committed line carries `█ ` in the transcript,
    which has no frame. Named ANSI only, and both ends of the pair are the
    theme's.
15. **`bash` is confined by the kernel, not by strings.** Explore mode denies
    writes outside two directories — the session scratch, and the project's
    `plan/` under the state tree, which survives exit so a plan outlives the
    session; neither is executable — and exec outside an allowlist, the
    built-in set plus the config's `explore_commands`, taken as given
    (Landlock/Seatbelt, plus seccomp denying `io_uring_setup` and the mode,
    owner and xattr calls, which Landlock cannot mediate), in a session of its
    own so it cannot `TIOCSTI` into axe's prompt; it degrades with one startup line, which the history
    carries too, because the model must not be told a rule the kernel is not
    holding. The allowlist is a
    convenience guard, not the containment: it carries the common inspection and
    tooling set, interpreters and package managers included, and leaves out
    daemons that write through another process (`docker`, `systemctl`), setuid,
    and mode/timestamp tools (`chmod`, `touch`), which Landlock cannot see.
    Normal mode keeps only `no_new_privs` and the scrubbed environment. The
    network is confined in neither mode: a child connects where the user
    connects, `!cmd` included. A leading-word check is never a substitute.
    A stdio MCP server gets the same two writable directories in explore mode
    and the same seccomp filter and session, and keeps exec: the allowlist is a
    convenience for `bash`, and `npx`/`uvx` start a runtime a leading-word
    check would refuse. An HTTP server has no process to confine, and the
    network is unconfined in both modes anyway. A process cannot be narrowed,
    so `/explore` restarts every server.
16. **One version, in `Cargo.toml`.** `env!("CARGO_PKG_VERSION")` is the banner
    and `--version`; `flake.nix` reads the same file. The `ship` skill bumps it
    per semver (pre-1.0: patch for a fix, minor for a capability, a breaking
    change bumps minor until `1.0.0`), and only when the binary changes: `src/`,
    `Cargo.toml`/`Cargo.lock`, or `INTERNAL.md`, which `about` compiles in. A
    harness, CI or doc-only change keeps the version, so it releases nothing.
    No second copy and no generated file — except `src/catalog.txt`, the
    models.dev reasoning snapshot `catalog.py` writes and `catalog.rs` embeds.
    There are prebuilt binaries only for Linux: CI packages a static musl
    `x86_64`/`aarch64` tarball per version and the release workflow publishes
    it, and `install.sh` uses one when the platform matches, the checksum
    holds and the binary runs there. `install.sh` installs the flake on NixOS
    and otherwise builds with `cargo install --git` (naming cargo and stopping
    when the machine has none). `axe upgrade` upgrades the nix profile element
    of a store binary, refuses one the system package manager owns, and else
    re-runs `install.sh`.

## Architecture

- `main.rs` — what a session is: the flags (`-C`, `-m`, `--thinking`,
  `--subagents`, `--explore`, `--prompt`, `--no-session`), the lifecycle (startup chooser,
  `/sessions`, `/new`,
  naming), model selection (a chooser that typing narrows) and direct thinking
  level selection,
  slash commands, driving a turn (`messages_turn`, `turn`), and the screen's sink
  (`ChannelSink`). Two producers (keys, a turn) feed
  one `mpsc` channel; the main thread applies events and draws once per batch.
- `repl.rs` — the terminal's line loop: the key thread and the cursor-report
  filter, `readline`, the chooser's keys, `pump` for work behind a live prompt,
  and the queue the frame draws while a turn runs.
- `startup.rs` — the process bootstrap: config, providers, instructions,
  skills, the MCP start, the splash (`StartLog`, the lines the transcript
  opens with), and the session the first line runs.
  Provider setup too — the first start's and `/provider`'s — because a
  provider is checked the way the start asks it. The
  model-selection strings the info row and the model chooser report are here
  too, because this is where the choice is made.
- `prompt.rs` — the system prompt: the built-in rules, then the instructions and
  the skills catalogue, built once as the prefix every request shares.
- `clip.rs` — the clipboard and `Alt+Q` (`quote`): a copy goes to the terminal
  itself as OSC 52 (inside tmux both plain, for its `set-clipboard`, and in a
  DCS passthrough, for outer terminals whose terminfo has no `Ms`) and to the
  tools that put a selection on it (`tmux load-buffer`, `wl-copy`, `xclip`,
  `xsel`, `pbcopy`, tried in that order on a thread of its own; nothing
  reports back, since OSC 52 has no answer to wait for; the escape is cut at
  100 KB, the tools take the selection whole), and the tools that
  report the host's selection (`tmux show-buffer`, `wl-paste`, `xclip`,
  `xsel`, `pbpaste`), the order the environment puts them in, the cap, and the
  blockquote a press lays on the prompt. A drag axe saw is its own selection
  and is quoted as it stands; any other is the host's, asked for by name.
- `catalog.rs` — the embedded models.dev thinking snapshot: ladder, default,
  provider/model resolution, conflict shapes and the clamp.
- `store.rs` — the session on disk and the live history that feeds it:
  `Messages`, the request's parts by name (the prompt, the starting notes, the
  conversation), and `Live`, whose one `push` appends to both. The bytes the
  info row's fill is estimated from are counted there.
- `ui.rs` — the screen: the alternate-screen viewport, the transcript axe holds
  (`log` of items, `rows` of them wrapped at the current width), and the live
  frame below it (`Frame`, a layout from what the frame shows — the prompt's
  rows, the queued lines, the candidates — and from the mode for a chooser).
  Key mapping, the caller's slash and path completers, the chooser, `write` for
  transcript blocks, and the wheel and scroll keys over a `view` counted back
  from the tail. The mouse is always axe's: `mouse` reads a drag over the
  transcript against the rows it keeps, paints them reversed in the same paint
  as the frame, copies the text on release and keeps it for `Alt+Q` until the
  selection goes. A click opens what the row carries — a clipped `bash`
  command, a failed call's whole result — in place, under the row, and a second
  click or Esc puts it away. The info row is pieces (`Info`), each with its own
  ANSI color: the caller says what a piece is, the screen how it looks. A line
  Ctrl-C settled waits on the screen (`take_dropped`) until a session writes it,
  because the screen sees the key wherever the prompt is live and no session is
  in reach behind a `!cmd`. `Block`
  and `separated` are the one rule for the blank row between two blocks, which
  both writers use.
- `editor.rs` — the prompt's buffer and motions: a char cursor, the kill ring's
  one slot, and the keys readline taught everyone. No screen, no menu, no turn.
- `complete.rs` — path completion: the token at the cursor, listed against the
  working directory as whole lines. Directories carry a `/`, dotfiles wait to be
  asked for, and `@` keeps the token's list open until Enter takes a path and
  drops the `@`. Only a line's first
  token completes without it: a path in a message is prose. `ui` reaches it
  through a function pointer, so the screen never touches the filesystem.
- `slash.rs` — the slash-command menu: what can follow each command, from a
  snapshot of the session (model specs, thinking levels, skill names, MCP
  servers and whether each is running). Bare names match fuzzily in table
  order with a prefix first; arguments match case-insensitive substrings with
  prefix hits first, and only the command's
  own menu is listed. `main` pushes a fresh snapshot into the screen's shared
  completion closure whenever the session state changes, so `ui` holds no
  command table and no session state.
- `render.rs` — transcript text: `Paint`, and what a call, a command, a child
  session and a reasoning line look like. The screen renders the same spans as
  cells. `⏺` is a wide-fallback glyph like `ℹ` and `✚`: the double gap after
  it is a cell for the overflow.
- `turn.rs` — the turn loop: one request per round, the queue a typed line joins
  at a boundary, the `Sink` trait and the piped sinks (`PlainSink`,
  `TextSink`), `Echo` (what one finished call hands the screen: its rows, the
  failure's line, and what a click on each opens), and `History` (the one
  place a message is both appended to the request and written to the log; a
  subagent's record is written to the log alone).
- `summary.rs` — the two requests that are not a turn: the transcript a
  `/compact` summary sees, the tail kept verbatim beside it, and the naming
  request's prompt and parse. `main` decides when they run; this decides what
  they send.
- `text.rs` — control bytes, the output cap, the one place a `Style` becomes
  ANSI, and the one writer of stdout and stderr while no `Screen` exists
  (`out`, `err`, `warn`).
- `markdown.rs` — markdown: `pulldown-cmark`'s events built into blocks and
  inlines (CommonMark, GFM tables and strikethrough; HTML tags dropped but
  `<br>`), the nesting and table caps, URL checks, and the renderer. `Stream`
  feeds it a line at a time and lays a block out when it ends, asking the
  parser where a block ends.
- `api.rs` — model listing, chat request, SSE parsing, tool-call accumulation.
- `http.rs` — URL parsing, HTTP/1.1 over `TcpStream`/rustls with request bodies
  and response headers, body decoding (`Content-Length`, chunked, EOF), line,
  header and body caps, timeouts, cancellation by closing the socket.
- `config.rs` — load and validate the config; resolve the `agents` file.
- `state.rs` — per-directory state: the cwd key, load, an atomic write, the
  prompt history file `Up` and Ctrl+R walk, and `default.json`, the model and
  the `provider/id` thinking levels a directory without a selection follows.
- `sessions.rs` — meta sidecar and append-only JSONL body per session; listing,
  search, removal (meta and body alike), system gzip for old bodies, UTC stamp,
  the compaction marker a body continues from, and the `role: "subagent"`
  records the loader keeps out of the request and hands to replay.
- `tools.rs` — tool registry, schemas, generated prompt, local tools, `bg`'s
  task registry (a task is a child the turn does not wait for — `bg start`, or
  a `bash` call past its wait — which `bg check` polls; confined when it
  starts, and killed
  with the session: at a boundary, `end_session`, and at exit, `cleanup`), `about`,
  `agent` (the binary spawned again, sessionless, always a `bg` task: the
  child's stdout is the task's output, its stderr the trace, its record
  display-only), and `Mode`: the tool
  set a session runs with, and the note and denial that announce it.
- `web.rs` — `fetch`/`web_search`: host guard, HTML tokenizer, sanitizer,
  Brave/DuckDuckGo parsers, paging.
- `skills.rs` — Agent Skills discovery, the frontmatter subset, the catalogue,
  and the body read on `/skill:` activation.
- `sandbox.rs` — `unsafe` syscalls: seccomp, Landlock, Seatbelt, exec allowlist,
  and the two directories explore mode may write: the session's scratch and the
  project's plan. The write-only ruleset an MCP server gets is built here too.
- `signals.rs` — the other `unsafe`: SIGINT, SIGTERM and SIGHUP write one byte
  to a self-pipe, and the thread it wakes records the signal; the main loop
  acts on it (terminal back, exit chain, `128 + signal`), and a main loop that
  cannot within a moment is left by a hard `_exit`, because a signal does not
  unwind.
- `mcp.rs` — MCP servers: the two config files and their merge, the project
  file's approval record, both transports (a process with its reader thread, or
  streamable HTTP with session ids and SSE), the headers a remote request
  carries, tool names, the fixed catalogue, `/mcp`, and the restart a mode flip
  needs.
- `upgrade.rs` — `axe upgrade`: a store binary belongs to a nix profile element
  and is upgraded through it; a binary under `/usr` is the package manager's;
  every other install is the one `install.sh` made, so the script is asked
  again.

## Conventions

- Errors are `String`, user-facing, prefixed with context (`connect host:port: ...`).
  No error crates.
- Keep functions short; comment only non-obvious behavior.
- Transcript output is complete lines. `Screen::text` collects markdown;
  `Screen::output` writes the binary's own text one line per line. A block never
  begins or ends with a blank row: the one blank between two blocks is the
  writer's, and consecutive tool calls are one block.
- Markdown is the model's and the user's, never the binary's. Blocks are laid out
  when they end; the live row says what the turn is doing, not the unfinished line.
  A stream lays out the blocks the same text at once would: a blank line ends a
  block only when the next line cannot continue it, and for a list that is an
  item at an indent already open. A row wider than the field takes the rows it
  needs — a code row keeps its indent, and the quote or item it sits in, on
  every row it takes. The user's own line is the exception: it is echoed as it
  was typed, no markdown, so the transcript is an exact record of what the model
  was handed, a pasted block on the rows the prompt showed.
- Style comes from `Paint` in `render.rs`, rendered as cells or ANSI: it is the
  only table of what the binary itself says, and `Info` names a variant rather
  than defining one. Markdown owns its inline styles (`BOLD`/`ITALIC`/`CODE`/
  `LINK` in `markdown.rs`), which model text alone reaches and `Info` never
  names.
- Colors are the terminal's, never axe's: named ANSI only (`Color::Cyan`,
  `Color::Red`, …), never `Rgb`, `Indexed`, or a hex value of our own. The
  user's theme decides what each one is, so axe needs no theme and lands in the
  shell's colors wherever it runs. A new color is a new `Paint` variant, and it
  has to mean something.
- Tool names and descriptions are part of the prompt. Change them deliberately.
- `INTERNAL.md` is the contract the model reads: `about` returns it byte for
  byte, and a test refuses one missing a command, config key or tool. `README.md`
  is the human page — the GitHub front door, short and pointing at the manual.
  Both stay factual and in the same commit as the behavior they describe.
- MCP: a server's tools are read once, when it starts, because tool schemas are
  the cached prefix — a restart is the boundary, and `/mcp` says when a file
  changed. A server starts with the session unless its entry says
  `"autoload": false`; then it starts on `/mcp load <name>`, its tools are
  appended to the catalogue (`mcp::generation` tells `tools::definitions` to
  rebuild), and the one prefix break is the user's choice. The catalogue only
  grows: nothing unloads, and a mode flip restarts the loaded servers under the
  names the model already saw. Names are `mcp__<server>__<tool>`, sanitized
  and hash-suffixed past 64 characters, so a server can never shadow a
  built-in or another server's tool. A project entry may replace a global one
  by name, whole, but never edits it: whether a global server loads at start
  is the global file's to say, and a project's own entries carry their own
  `autoload`. The file is code, so it needs one approval per content hash
  (`mcp-trust.json` in the project's state directory), and the prompt shows the
  commands and the `$NAME` variables each entry reads — the same names the
  start expands, and `/mcp` reports that record, not whether entries are in
  force. A remote entry
  authenticates with the bearer its own `headers` name; axe never sends a
  token to a server the entry did not name, and reads no other auth store.
- Skills: a directory with `SKILL.md` is the unit; only the frontmatter is read at
  startup, the body on demand. The catalogue is appended last in the system
  prompt, after the instructions, so the part above it stays byte-identical.
  Project roots stop at the repository root; without a `.git`, only cwd counts.
- A line typed during a turn joins it at the next round boundary: the turn's
  thread drains the queue there and appends every line to the history, so the
  model reads it while it works instead of after the last round. A round already
  streaming cannot see it, and a command — `/model`, `/sessions`, `!cmd` — needs
  the session and the screen, so it waits for the turn to end and is dispatched
  by the REPL loop like any line typed while idle. The frame stacks the waiting
  lines, one row each, under a blank row and over the hint; `↑` takes every line
  the turn has not read back onto the prompt, above what was typed, and empties
  the queue. A queued line is taken, not committed, so its memory is owed where
  it lands — the turn carries the lines it read out of the drain, the loop
  remembers the ones handed back — and every submitted line is remembered once.
  Shift+Tab during a turn is the same boundary: the box and the info row flip
  at once, the turn's thread reads the mode the prompt shows at each boundary,
  and a change there pushes the mode note, restarts the MCP servers and runs
  every later call under it. A flip no boundary reached is taken when the turn
  ends; two flips are none. `/explore` typed mid-turn is a command and waits.
  `/thoughts` waits too, for its notice and its write, but it is display, not
  history: its flip reaches the sink at once, and `↑` taking it back undoes it.
- A child session's answer and trace are logged beside its call as a
  `role: "subagent"` record carrying the call's id: the loader keeps it out of
  the request and replay draws the same summary row and the same click. The
  parent model reads only the task's output, never the trace. A child is
  always a `bg` task, so a record written now carries its task id and no
  answer; a record from when `agent` blocked the turn still draws its own.
- Sessions: `<id>.json` is the mutable sidecar; `<id>.jsonl` is append-only; bodies
  older than `sessions::KEEP` are gzipped. The sidecar stays readable, so listing
  and search work without unpacking. A compacted body carries a marked summary,
  then the verbatim tail the compaction kept, and the loader returns the
  messages from the last marker on, with the marker's key stripped: the marker
  is a file record, never a request field. A kill between a call's record and
  the result's leaves a gap no provider takes, so the loader answers every call
  the body left open — the call was not run, and it says so — and drops a
  result whose call is not there, in memory only: the body stays append-only
  and reading it again gives the same repair, with one warning naming it.
  Compaction is manual (`/compact`) and automatic when the request plus its
  reserve crosses the window — the reserve is `config::COMPACT_RESERVE` or the
  provider's `max_tokens`, capped at half the window — or at the token count
  `/compact --at N` keeps on the session's sidecar (`0` clears it); the tail is
  `config::COMPACT_KEEP` tokens cut at a user or assistant message so a tool
  result never loses its call, and a history inside the tail is summarized
  whole. The summary reaches the transcript once, as its own block under the
  notice that records it; a resume starts from it without printing it again. The system prompt and
  mode notes are never logged; resume rebuilds them. A title and summary are
  generated once, after the first answer; failing that, the first request
  stands in. The project directory also holds `plan/`, the one writable path
  explore mode keeps across sessions, `history.jsonl`, the prompt lines typed
  there: one JSON string per line,
  the newest 500, the same `0600`, and `mcp-trust.json`, the approved project
  MCP files by path and content hash. A blank, a leading space and a repeat of
  the newest are not steps; a line Ctrl-C settled is a step like a submitted
  one, with no block in the transcript to show for it.
- A session boundary is `/new`, a resume and the process's exit alike: the
  session's `bg` tasks are killed and forgotten (`tools::end_session`), their
  undelivered notes dropped, and the title request in flight cancelled, so
  nothing a session started outlives it or talks into the next one. The exit
  chain — MCP servers, then child groups (tasks and a foreground `bash`
  child), then the scratch — is `main::reap`,
  run once however the process ends, so a signal that lands while the session
  is already ending does not signal a group id the system recycled.
- The model reads the line as it was committed: `parse_command` matches the
  trimmed form, so a command is typed with spaces around it, but the message it
  hands over is the bytes the transcript echoed. A line of nothing but spaces is
  no message at all — it leaves no block and no history step.
- `!cmd` is the user's shell. It runs through `tools::execute`, its output joins
  the history as a `user` message, no turn follows, and explore-mode write
  confinement does not apply. It leaves the line a call leaves — `render`'s
  `shell_echo`, glyph and all — and its words under it, not the `exit: N` header.
- Commit messages: imperative, one feature per commit.

## Provider notes

- `llm.local`: `http://llm.local:8000/v1`, plaintext, close-delimited bodies.
- DeepSeek: `https://api.deepseek.com`, `DEEPSEEK_API_KEY`; model list reports
  `context_window`.
- OpenCode Go: chat `https://opencode.ai/inference/go/openai/v1`, models
  `https://opencode.ai/inference/go/v1/models`, `OPENCODE_API_KEY`, stable
  `x-opencode-session`. Free-tier models 403 outside OpenCode. Console keys expire;
  an OAuth access token also works as a Bearer token.
- Mistral: `https://api.mistral.ai/v1`, `MISTRAL_API_KEY`.

## Build and test

```sh
cargo build
cargo test --locked   # parsers, caps, keys, layout, the binary itself — and live
                      # runs: a shell, loopback, a spawned `axe` (tests/piped.rs)
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

`rust-toolchain.toml` pins the compiler and its `rustfmt`/`clippy`: rustup
reads it in the checkout, and CI installs the same one, so a new lint lands
on both in the same bump rather than on whichever runner updated first.

No test reads the terminal it runs in: an agent's shell keeps stdin open, so a
test that waited for its end would hang the gate. Read input through a reader
the test supplies. `clippy.toml` holds these rules as lint errors: no
`io::stdin()` outside its owners, and no `env::set_var` outside
`state::testenv`, whose lock keeps parallel tests from moving `HOME` under
each other.

`harness.py` is the UI loop: `mock.py` + tmux pty + virtual terminal. It needs
python3 and tmux (pyte for `--term pyte`). CI runs the journeys below, so a
regression in the screen, the confinement or the MCP approval fails a build rather than waiting for a person:
the deny and the allow, the mid-turn queue, a resize, fetch paging with the host
guard, `/compact`, a click that opens a failed call's whole text in place, the
wheel that scrolls the transcript, a mouse drag that selects the transcript and
quotes it, a drag in the prompt box that selects and quotes the line being
typed and a click there that puts the cursor, a
project MCP file that asks once, and the
notification a finished turn sends (`--notify VIA` sets it with no wait;
`--expect-raw`/`--refute-raw` read the bytes the pane received, escapes
included). `--work DIR` keeps one directory and its state; `--wait` and
`--timeout` bound idling; `--bin` selects the binary; `--ansi`/`--scroll` control
the dump, and `--expect`/`--refute` make it an assertion. See `harness.py --help`
and `mock.py` for fixtures and replies.

`@resize:COLSxROWS` resizes the pane between steps, which is what a terminal
split does; it is how the frame's re-anchoring and the transcript's rewrap are
checked. `@mouse:KIND:COL:ROW` sends a mouse event as the SGR bytes a terminal
would (`down`, `drag` or `up`, 0-based column and row), which is how a drag and
a click are checked; `@wheel:up|down:COL:ROW` is one wheel notch.
`@buffer:TEXT` sets
the tmux buffer, which is the selection `Alt+Q` asks the multiplexer for. The
screen is axe's own, so tmux's scrollback is not the transcript: axe holds the
oldest row and `--scroll` has none to capture. `--term pyte` (`python3-pyte`)
drives axe through a pty read by pyte as well as tmux does: both are a terminal
axe draws into.

```sh
./harness.py --term pyte --size 60x30 --wait 1 'text:aaa' '@resize:40x30' 'text:bbb' --expect $' aaa\n'
```

`fetch:PAGE` has the mock call `fetch` on a fixture page (plain, inject, big,
image, redirect, latin1, slow); `PAGE@START+CHARS` sets paging. The harness serves
those pages on loopback and sets `AXE_FETCH_ALLOW_LOCAL=1`; that variable is a
**debug- or test-build knob only, off by default; a release build ignores it**.
`--no-fetch-local` checks the refusal. `show:x` streams the last tool result back.
`--no-config` starts with no config file, so axe runs first-run setup; a typed
`$MOCK` becomes the mock's base URL.

`web_search` asks fixed public hosts; `tool:` can call it. A `tool:` turn keeps
calling the same tool, so end it with `!Escape` and read the result with `show:`;
the first line says which engine answered. `BRAVE_SEARCH_API_KEY` selects Brave;
unset means DuckDuckGo, and a bogus value exercises the fallback.

`/compact` needs a history to summarize: one turn, then the command. The mock
answers a request whose system prompt starts with "You summarize" with a fixed
markdown summary, which the transcript carries under the notice.

```sh
./harness.py --wait 1 'text:hi' '/compact' --expect 'Mock summary of the session'
```

Skills are checked with a `.agents/skills/<name>/SKILL.md` under `--work DIR`:
`/skills` lists it and `/skill:name` runs the body. The sandbox is checked the
same way: `tool:bash:{...}` takes JSON arguments and loops; end with `!Escape`
and `show:`. Normal mode is a `!cmd` line, which does not loop. Examples:

```sh
./harness.py --scroll 400 'tool:bash:{"command":"head -n 1 tmux.conf"}' '!Escape' 'show:'
./harness.py --scroll 400 'tool:bash:{"command":"echo x > /tmp/p"}' '!Escape' 'show:'
./harness.py --scroll 400 'tool:bash:{"command":"tmux -V"}' '!Escape' 'show:'
```

The first is the allow — `head` is on the list, and its work is still write-
confined. The other two deny on the kernel: an unwritable path, and an exec
outside the allowlist — interpreters are on that list deliberately (their
mutation is a write), so the deny needs a name the list does not carry. A
`!cmd` line is the escape hatch, and the harness reads an argument starting
with `!` as tmux keys, so prefix it with a space: `' !make'`.

A child session is a `bg` task, and the mock's `tool:` reply loops until it is
escaped — an `agent` call returns at once, so the loop would start a child per
round. `once:REPLY` asks for that reply once: the round after its tool result
answers `text:done` instead.

```sh
./harness.py --size 80x24 --scroll 0 --wait 1 \
  'once:tool:agent:{"prompt":"text:child answer"}' \
  --expect '⏺  agent (text:child answer, background task 1)' \
  --refute '[bg] task 1: exit 0' --expect 'child answer'
```

MCP is checked with a project file that names `sh` and a fixture server: the
first start asks, `y` runs it, `!Escape`/`show:` after a `tool:mcp__t__echo:{}`
turn reads the answer, and a second start asks nothing because the hash matches.
A tool you have not configured is absent from the array, not refused.

```sh
mkdir -p w/.git && printf '{"mcpServers":{"t":{"command":"/bin/sh","args":["/abs/srv.sh"]}}}\n' > w/.mcp.json
./harness.py --work w --scroll 300 --timeout 12 'y' '/mcp'
```

The mid-turn queue is checked by queueing a line while a slow call runs, and
letting the mock answer it: the second argument lands during the tool call, and
the reply ends the turn instead of the `tool:` loop it would otherwise be
(`!Space` arguments hold the harness open until the boundary passes). `!Up`
during the same call takes the lines back instead: they land on the prompt, and
the turn ends without reading them.

```sh
./harness.py --wait 1 --scroll 20 'tool:bash:{"command":"python3 -c \"import time;time.sleep(6)\""}' hello '!Up' '!Escape' '!Escape' --expect '│ hello'
```

```sh
./harness.py --wait 1 'tool:bash:{"command":"python3 -c \"import time;time.sleep(6)\""}' 'text:done' '!Space' '!Space' '!Space' '!Space' '!Space' '!Space' '!Space' '!Space' '!Space' --expect done
```
