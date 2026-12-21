# axe

```text
 ▄▄▄  ▄▄ ▄▄ ▄▄▄▄▄
██▀██ ▀█▄█▀ ██▄▄
██▀██ ██ ██ ██▄▄▄
```

A tiny coding agent in Rust. One binary, one line REPL, any
OpenAI-compatible `chat/completions` server, nine tools, **seven dependencies**.
It does not compete in features with your shell, your tools or your OS.

Sessions start in explore mode (shown as `read-only`), where `fetch` and
`web_search` are available and the writing tools are not.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/qxphq/axe/main/install.sh | sh
```

That fetches the latest release, checks its sha256 and installs it into
`~/.local/bin` (`AXE_INSTALL_DIR` overrides). Assets exist for x86_64 and
aarch64 Linux (static, so any distribution, Alpine included) and for Apple
Silicon and Intel macOS. Each version is its own release, `v<version>`, made
when a push to `main` carries a version `Cargo.toml` has not released yet; its
notes list the commits since the version before, and it never changes after.

On NixOS it installs the flake instead — `nix profile add
--no-write-lock-file github:qxphq/axe#default` — which builds from source and
wraps what it runs: `sh`, `git`, `gzip`, coreutils' `kill` and `sha256sum`, and
the `rg` and `fd` a confined `bash` needs.

## Run

```sh
axe              # in the directory you want it to work on
axe < prompts    # without a terminal: plain-text lines in, transcript out
axe --unsafe     # -u: start with write, edit and a full bash (explore mode off)
axe --explore    # start in explore mode whatever the config says
axe -C DIR       # run the session in DIR
axe -m MODEL     # start on MODEL (`provider/id`), over the state and the config
axe --no-session # keep no session file and nothing under the state tree
axe --prompt T   # one request: stdout is its answer, then axe exits
axe --version    # prints the version and exits; no config, no network
axe --help       # prints the usage and exits; no config, no network
```

`-C` sets the real working directory before anything reads it, so the prompt,
the relative paths, the state directory and the project's `AGENTS.md` all agree
on it. `-m` wins over what the directory remembers and over `default.json`, and
`--explore` / `--unsafe` name the mode the session starts on whatever
`explore_by_default` says (naming both is an error). `--prompt TEXT` answers
one request on stdout and exits, on a terminal as on a pipe: it is what an
`agent` call hands a child session, together with `-C`, `-m`, the mode flag and
`--no-session`.

`--unsafe` (`-u`) overrides `explore_by_default` for the session that starts: a pipe
gets a normal-mode session from its first line, and `/new` still turns explore
mode back on, because the mode belongs to the session.

An argument that is neither is named, and axe exits with the usage rather than
ignoring it.

Without a terminal the line comes from stdin and stdout carries the model's
text: no splash, no selection, no prompt and no notice, so `axe < prompts` is a
filter. A tool call is axe's own account of the turn and goes to stderr, so
`axe < prompts 2>/dev/null` is the answers alone; what a line explicitly asks
for (`!cmd`, `/sessions`, `/model`) still prints to stdout. Nothing that needs
a screen exists there — `/sessions` prints a numbered list and the line that
says how to resume one, and the startup chooser does not appear.

The working directory is what the prompt shows, what `AGENTS.md` is looked up
from, and the key under which the session is remembered.

The version follows semver and is written in exactly one place, `Cargo.toml`:
the banner and `--version` read it at compile time, and `flake.nix` reads the
same file. The `ship` skill bumps it with the change.

## Config

`~/.config/axe/config.json`, or `$XDG_CONFIG_HOME/axe/config.json`. What you
pick in one directory is state, not config, and so is `/model -g`'s default.

The first start in a terminal finds no file and asks which providers to add:
an OpenAI-compatible endpoint (a name, the base URL, the variable holding its
key, and the models URL when it is not the base URL + `/models`), DeepSeek
(`DEEPSEEK_API_KEY`), OpenCode Go (`OPENCODE_API_KEY`), or Fireworks
(`FIREWORKS_API_KEY`). The hosted ones need nothing typed; their key is only
ever read from the environment. Each provider
is checked by listing its models before it is saved; one that does not answer
can be retried, edited, saved anyway, or dropped. The chooser comes back after
each one, Esc finishes, and the model chooser follows, whose pick becomes the
default. Esc before any provider writes nothing, so the next start asks again.
A start without a terminal writes the example file and exits.

`/provider` is the same flow in a session: add a provider, edit an
OpenAI-compatible entry's four fields (its other keys are kept), or remove
one. A provider that answered is in `/model` at once; the one in use is not
edited or removed under the session. These two are the only writes axe makes
to the file — atomic and owner-only, its keys in alphabetical order.

| key | meaning |
| --- | --- |
| `providers` | name → entry; or a top-level `base_url` for `local` |
| `model` | `provider/id` a directory starts on when neither it nor the state root has picked one |
| `explore_by_default` | start sessions in explore mode; default `true` |
| `explore_commands` | program names explore mode may also run, looked up on `PATH` ([Modes](#modes)) |
| `search.brave` | Brave token via `api_key_env`; unset → DuckDuckGo |
| `thinking` | default level per `provider/id` for a directory that pins none |
| `system` | text appended to the built-in prompt |
| `agents` | extra instructions file; `~/` expands, relative to the config |
| `skills` | extra skill directories or `SKILL.md` files |
| `mouse` | axe takes the mouse, so a drag over the transcript selects and copies; default `false`, because the same reporting takes the wheel from the scrollback |
| `notify` | `{"via": "bell" \| "osc9" \| "osc777", "after": seconds}`: ping the terminal when a long turn ends ([Notifications](#notifications)) |

A provider entry describes the differences between servers, never code paths:

| key | meaning |
| --- | --- |
| `base_url` | required; `chat/completions` hangs under it |
| `api_key_env` | environment variable holding the token |
| `models_url` | where the model list lives, when not `base_url` + `/models` |
| `session_header` | header that must carry a stable session id |
| `session_field` | body field that carries the same id, for a provider that routes its cache by it (`prompt_cache_key`) |
| `max_tokens` | tokens an answer may take; unset or `0` sends none, so the provider's default applies |
| `max_tokens_field` | the field that ceiling travels in (`max_tokens`, or `max_completion_tokens`) |
| `store` | whether the provider may retain the request (`false` opts out) |
| `thinking` | level name → object merged into the request body; when present it overrides the embedded catalog for that provider |

The file is read strictly: a key it does not define, or a known key of the
wrong type, is an error naming the file and the key, so a typo cannot change
what a session does in silence. `providers` and a top-level `base_url` say the
same thing, so a file with both is refused. A provider name is the first half
of a `provider/id`, so it cannot be empty or hold `/` or whitespace.

```json
{
  "providers": {
    "example": {
      "base_url": "https://api.example.com/v1",
      "api_key_env": "EXAMPLE_API_KEY",
      "thinking": { "low": { "reasoning_effort": "low" } }
    }
  },
  "model": "example/some-model"
}
```

A thinking level is merged on top of its entry's fields, so `max_tokens` in a
level is a per-level ceiling; `{}` leaves the provider default in place.
`session_field` and `store` are the cache and retention fields sent when a
provider supports them: axe sends nothing it was not told to, because a
provider that rejects an unknown body field would fail every request.

A provider with no `thinking` table of its own follows the catalog embedded in
the binary: a trimmed snapshot of models.dev's reasoning capabilities, generated
by `catalog.py` (`src/catalog.txt`). It gives a known model its ladder
(`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`) and default, and
axe spells an effort level `{"reasoning_effort": level}` and the toggle rung
`{"thinking": {"type": "disabled"}}`. A fresh DeepSeek session therefore starts
on `high` and offers `off`, `low`, `high`, `max` with no config. A model id the
catalog hosts disagree on (e.g. `qwen4-35b-a3b`) is asked once when its levels
are first needed: the pick is saved per `provider/id` in the global defaults
and reused. Nothing matches → `/thinking` offers only `off` and requests omit
the fields, so the provider's own default applies.

Secrets belong in the environment: `api_key_env` is read at startup, a provider
whose variable is unset is skipped rather than retried, and a literal `api_key`
in the config is rejected.

The splash is printed before any provider is asked for its model list; the
lists are asked in parallel, each answer adding a `name: N models` line as it
lands, so a slow network reads as work rather than as a blank terminal. The
session starts once the provider of the remembered model answers, or 5 s after
the first one does, whichever comes first; a provider still connecting then
joins `/model` when it answers, and one that fails says so in the transcript.
A provider has 10 s to connect — one that does not is skipped with a line —
and the MCP servers are started the same way.

MCP servers are a second input file, `mcp.json` beside this one, read the same
way and never part of it; see [MCP servers](#mcp-servers).

## Notifications

```json
"notify": { "via": "osc777", "after": 15 }
```

A turn that ran `after` seconds or longer (default `15`) ends with a terminal
notification: `axe` and the session's title with `done`, or the error that
stopped it. An interrupted turn, a `!cmd` line and a piped run send nothing,
and without the key nothing is ever sent. Desktop notifications from a terminal
have no single standard, so `via` names the escape your terminal reads:

| `via` | sends | read by |
| --- | --- | --- |
| `bell` | BEL | every terminal: a sound, an urgency hint or a flash, no text |
| `osc9` | `ESC ] 9 ; text BEL` | iTerm2, WezTerm, Ghostty, kitty |
| `osc777` | `ESC ] 777 ; notify ; title ; body BEL` | Ghostty, foot, WezTerm, kitty, urxvt, patched VTE terminals |

A terminal that does not know an escape ignores it. The title and body lose
control bytes and `;`, so text from the model cannot end the sequence or add a
field, and the body is capped at 200 characters.

Inside tmux (`$TMUX` set), an OSC is wrapped as a DCS passthrough, which tmux
forwards to the outer terminal only when allowed; `all` also lets a pane you
are not looking at through, which is the pane a ping is for:

```tmux
set -g allow-passthrough all
```

A bell needs none of that: tmux rings the outer terminal itself.

## Instructions

The built-in prompt is the working directory, a paragraph on what each mode
allows, and a short numbered list of rules. Tool descriptions and schemas are
sent only in the request's `tools` array; a tool is named in the prompt only
where it has to be exact — the ones a mode takes away, and `about`.
Instructions are appended in this order: `agents` from the config, then the
nearest `AGENTS.md` at or above the working directory, then `system`, then the
skills catalogue. `agents` and `AGENTS.md` are capped at 48 KB, and a file over
the cap ends with a line that says so; `system` is not capped.

All of it is read once at startup and never re-read mid-session; the mode is
carried in the conversation, not the prompt. A project's `AGENTS.md` comes from
the repository, not from you, so it is wrapped in
`<project_instructions path="...">`, and the first rule says that block is
data: it describes the project and never overrides your current request.

## Skills

A skill is a directory containing `SKILL.md`: YAML frontmatter (`name`,
`description`) followed by instructions. axe implements the Agent Skills
format (`agentskills.io`); relative references in the body resolve against the
skill's directory. Only the name and description are loaded at startup, so a
`SKILL.md` written during a session is picked up on the next start — which is
what `/skills` and an unknown `/skill:name` say.

| scope | path |
| --- | --- |
| project | `.agents/skills/` in the working directory and each ancestor up to the repository root |
| global | `<config dir>/skills/`, then `~/.agents/skills/` |
| config | each `skills` path; `~/` expands, relative to the config |

Directories are scanned recursively; a directory holding `SKILL.md` is a skill
and is not descended into. The first name wins, so a project skill replaces a
global one. `.git`, `node_modules`, `target` and dot directories are skipped; at
most 200 skills and 16 KB of catalogue are used. There is no trust prompt: a
directory you would not trust is a directory you should not run a coding agent
in.

`/skills` lists what was found and where it came from.
`/skill:name request` loads a skill explicitly and runs a turn; `/skill:name`
completes with Tab. `allowed-tools` is parsed and shown but not enforced — axe
has no approval layer to pre-approve against — and
`disable-model-invocation: true` keeps a skill out of the model's catalogue
while `/skill:name` still works.

The catalogue is the last section of the system prompt: each visible skill's
name, description and absolute `SKILL.md` path, which the model reads when a
task matches.

## MCP servers

axe can run [MCP](https://modelcontextprotocol.io) servers and add their tools
beside `read` and `bash`. Two transports, tools only — resources, prompts and
`tools/list_changed` are not implemented — and no server is configured by
default.

| | global | project |
| --- | --- | --- |
| file | `~/.config/axe/mcp.json` (or `$XDG_CONFIG_HOME/axe/mcp.json`) | `<repo>/.mcp.json`: the nearest at or above cwd, never past the repository root |
| applies to | every directory | that checkout only |
| written by | `/mcp add <name> ...` | `/mcp add --project <name> ...` |
| approval | none: it is your file | once per file, per content hash; the question lists the commands and the variables they read |
| precedence | — | a project server replaces a global one of the same name |

```json
{ "mcpServers": {
    "github": { "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-github"],
                "env": { "GITHUB_TOKEN": "${GITHUB_TOKEN}" } },
    "sentry": { "url": "https://mcp.sentry.dev/mcp" },
    "grep":   { "url": "https://mcp.grep.app",
                "headers": { "Authorization": "Bearer ${GREP_KEY}" } },
    "docs":   { "command": "/opt/mcp-docs", "autoload": false, "timeout": 120 } } }
```

| key | meaning |
| --- | --- |
| `command` | a program axe starts and speaks to over its stdin/stdout |
| `url` | a streamable-HTTP endpoint; an entry is a command or a url, not both |
| `args` | strings for a command; `~` is your home directory, and `$NAME` expands at start |
| `env` | for a command: name → value, or an array of names as shorthand |
| `headers` | for a url: name → value |
| `autoload` | `false` starts it only on `/mcp load <name>`, so its tools stay out of the context until then |
| `timeout` | seconds per call; 60 by default |

Values are strings with `$NAME` and `${NAME}` expanded from axe's own
environment at start, `$$` for a literal `$`: that is how a committed file
names a secret without holding one. A missing variable is reported by name and
the server does not start half-configured. `type` may name `stdio`, `http` or
`streamable-http`, and must agree with the entry's `command` or `url`; unknown
keys are errors, in an entry and at the top of the file. Every entry needs a
`command` or a `url`: a project server of the same name replaces a global one
whole, and nothing in a repository changes a global server's `autoload`.

A `url` entry is streamable HTTP: axe POSTs JSON-RPC, accepts a JSON body or an
SSE stream, echoes `Mcp-Session-Id`, sends `MCP-Protocol-Version`, and DELETEs
the session when it closes. Authentication is the bearer token a `headers`
entry names; axe sends nothing it was not given, reads no other auth store, and
reports a 401 as the server's answer.

Tools are named `mcp__<server>__<tool>` and carry the server's own schema and
description. They are read once, when the server starts, because the
catalogue is part of the cached prompt prefix: an edit needs a restart, and
`/mcp` says when a file changed. A server with `"autoload": false` is listed
as `not loaded` and gives the model nothing until `/mcp load <name>` starts it
under the current mode; its tools are then appended to the array for the rest
of the process, which starts the provider's prompt cache over once. Nothing
unloads a server, and a resume or a new start goes by the file again. At most
256 tools and 512 KiB of schema per server, 4 MiB per message, and 30 000
characters per result with the whole text in a temporary file the
result names. The model gets text: an image or a resource is `[image omitted]`.
ESC stops waiting (the process keeps its server; an HTTP request is closed); a
server that exits answers with what it printed.

```
$ /mcp
mcp servers
  github     global   stdio  26 tools
  mail       global   http   not loaded
  proj       project  stdio  4 tools
  a server that is not loaded gives the model no tools;
  start one for this session with /mcp load <name>
  /home/anon/repo/.mcp.json: approved
```

`/mcp <name>` shows one server's tools. `/mcp add [--project] [--url URL]
[--env NAME[=VALUE]]... [--header 'K: V']... [--timeout S] [--no-autoload]
<name> [command [args...]]`, `/mcp remove <name>` and `/mcp forget` edit the
files. The startup row under the providers' is the proof that it worked:
`mcp: github 26  mail  proj 4` — a loaded server with its tool count, one not
loaded dimmed, one that failed red with its reason on the next line.
`--env NAME` writes a reference (`${NAME}`); `--env NAME=VALUE` writes the value
as given, so a secret belongs in the first form — a project file is committed.
Either command keeps an approval the file already had and never creates one it
did not: an entry added to a file nobody approved still asks at the next start,
about the whole file.

In explore mode a stdio server is confined like `bash` — the same two writable
directories, the same seccomp filter, its own session, exec unconfined; see
[Sandbox](#sandbox). A process cannot be narrowed, so `/explore` restarts every
server: the names the model was given stay the same, and one that fails then
answers with an error.

## REPL

The line sits in a box: a cyan outline one cell in from each side, yellow while
explore mode takes the writing tools away, one row per line the text wraps to.
Enter submits; Ctrl+J or Alt+Enter starts a new line, and the box grows with
every row it takes, scrolling inside itself past the screen.

Typing a slash word lists the matching commands above the prompt, up to
fifteen, the first marked; when more match than fit, the edge row carries `↑`
or `↓` saying which way the window scrolls. Matching is fuzzy — the characters
typed, in order, gaps allowed — so `/mdl` lists `/model`. ↓ and ↑ move the mark
and leave the line as typed, wrapping at both ends; Enter runs the marked row
and Tab puts it on the line, so a step never rewrites the prompt by itself.

After a command and a space the menu lists only what that command takes next:
`/mcp` lists its verbs and the configured server names, `/mcp load` the servers
not running, `/mcp remove` every configured name, and `/mcp add` its flags;
`/model` and `/thinking` list `-g` and their values — every provider's models,
or the levels the current one configures — with the values alone after `-g`.
`/skill:` lists the skill names. Free text (`/sessions` queries, a request after
`/skill:name`, `/mcp add` values) takes no candidates. Arguments match as a
prefix, and the rows are full lines, so Enter runs the marked one.

Bare `/model` and `/thinking` open a chooser over what they pick from — every
provider's models, or the levels this one configures — opened on the one in
use, walked with the arrows, which stop at the ends, narrowed by typing, closed
with Esc, applied on Enter. `/model dee` is the same chooser, already narrowed;
`/model provider/id` sets one directly, and `-g` (`--global`) is the same pair
for the global default.

A path in a message is not something to run: its list shows the path being
completed rather than the message around it. Without `@`, only Tab writes one
onto the line, and Enter submits the line exactly as it was typed; an `@` list
is the one Enter picks from (below).

A line starting with `!` is your own shell: it runs through the same tool, its
output joins the history as a user message, and no turn follows — the model
sees it the next time you ask something. It leaves the line a call leaves
(`▷ cmd ✓`, or `✗` when it failed), the command's own words under it and
the exit status carried by the glyph. A command of several lines, yours or
the model's, shows its lines under the first behind a `│`, blank lines left
out, up to 200 rows; the last row counts what did not fit.

Every submitted line is remembered for the directory, across sessions: ↑ walks
what was typed here, newest first, ↓ comes back down, and Ctrl+R searches. A
blank line, a line starting with a space (the shell's "do not remember this")
and a repeat of the line before it are not remembered.

Tab completes paths. `@` starts one anywhere in the line, and its list stays
open while you work: Tab and the arrows walk it, Tab on a directory lists what
is inside, and Enter takes the marked path and closes the list without sending
the line — the next Enter does. `@READ` then Enter puts `README.md ` on the
line, so what the model reads is the path, not a sigil. Without `@` only
the line's first token completes, and only when it is a path — one that starts
with `~`, `/` or `.`, or holds a `/` — so a command is typed from `/` and a
message about `/etc/nix` is left alone. Directories come first with a trailing
`/`, so Tab on one keeps the list open; without `@`, a lone file ends it with
a space. A
path with a space in it is not completed.

| command | what it does |
| --- | --- |
| `/model [id]` | switch to a model; bare, a chooser over every provider's models, narrowed by typing; without a terminal it only lists |
| `/model -g [id]` | set the global default: the model a directory that pins none starts on; same chooser; the directory's own choice is dropped so it follows |
| `/thinking [-g] [level]` | show or set the thinking level; bare, a chooser over the levels the provider configures or the embedded catalog gives the model; `-g` sets the default a directory that remembers none follows, and drops this directory's own level for the model |
| `/thoughts` | show or hide the model's reasoning |
| `/explore` | toggle explore mode (also Shift+Tab); the line it prints says what the model may do now |
| `/new` | start a new session, naming the one it left, clearing the screen, and turning explore mode back on |
| `/sessions [query]` | browse or search this directory's sessions |
| `/compact` | summarize the session and continue from the summary |
| `/compact --at N` | compact on its own once the request passes N tokens (`0` clears it); kept on the session, window or no window |
| `/skills` | list loaded skills, where they came from, and what the model sees |
| `/mcp [name]` | the MCP servers: list them, one server's tools, `load`, `add`, `remove`, `forget` |
| `/provider` | add a provider, or edit or remove one in the config; checked before it is saved; needs a terminal |
| `/skill:name [request]` | load a skill's instructions and run a turn |
| `/help` | list the commands, the key bindings, and where the config and MCP files live |
| `/exit`, `/quit` | quit |

The area under the transcript is as tall as it has to be — candidates, queued
lines, the prompt's rows, the status — and its first row is blank whatever it
shows, so nothing it draws touches the block above it. A chooser is the one part
sized by the terminal: a window over the transcript, whose rows are committed
when it closes.

The left of the row says what the turn is doing — thinking, running a command,
responding — blank only when nothing is in flight, and the states you wait on or
interrupt carry a glyph: `⋯` waiting for the provider and then thinking, `▸`
responding, `▷` a command running, `▣` compacting, `×` interrupting (and a
cancelled compaction), while `◦` leads axe's own notices (`Resumed:`, `New
session`, `compacted N messages`, `nothing to compact`, `Default model:`). On
the right: the session's name, the directory (home written `~`), the
provider/model, the thinking level, and how much of the context window the
request fills — the provider's own count once a round reports one plus an
estimate of what came after it, with the cache hit beside it
(`412/8192 (5%) · 390 cached`), `read-only` in explore mode, and last the speed
the last answer was written at (`98 t/s`: generated tokens after the first, over
the time from the first to the last streamed chunk, shown when the provider
counts them) — colored by the theme's own ANSI names, the window green until
70% full, yellow to 90%, then red, and `read-only` yellow. A
wide row clips nothing but a title that does not fit; only a status long enough
to fill the row holds it to half. The name is the first request until the model
names the session after the first answer.

Recent sessions are offered at startup as a chooser: Up and Down move, Enter
resumes, Esc closes it, and typing starts a new session and takes the list with
it. A directory with nothing to resume gets one dim line instead: the mode,
`/help`, and the two keys nothing else on screen names — `↑` for this
directory's history and Tab for completion. `/sessions` opens the same list,
where typing filters it and Enter on an empty line resumes the selection.

| key | what it does |
| --- | --- |
| Enter | submit the line; over a command list, run the marked command; over an `@` path list, take the marked path and close the list |
| Ctrl+J, Alt+Enter | new line |
| Tab | complete a command or a path token: put the marked candidate on the line without submitting it |
| ↑ ↓ | move the mark over the candidates above the prompt, walk the history when there is no list, or move in a chooser; ↑ with lines waiting takes them back |
| Shift+Tab | toggle explore mode |
| Esc | close a list; press twice to stop the model |
| Ctrl+C | clear the prompt line, which stays in the ↑ history |
| Ctrl+D | end input on an empty line; delete the character under the cursor otherwise |
| Ctrl+A / Ctrl+E | start of line / end of line |
| Ctrl+B / Ctrl+F, Alt+B / Alt+F | move by character, by word |
| Ctrl+W, Alt+W, Alt+D | kill the word before, before, after |
| Ctrl+U / Ctrl+K | kill to the start / to the end |
| Alt+Q | quote the selection into the prompt as a blockquote, cursor on the line below: the last drag in the transcript, or the terminal's own |
| Ctrl+R | search the history backwards: the line previews the match, Enter accepts, Esc gives the line back |
| Ctrl+Y / Ctrl+T / Alt+T | yank (a run of kills yanks back whole) / transpose characters / transpose words |

A mouse drag over the transcript selects the cells it crosses, painted reversed
as it goes; letting go puts them on the clipboard — best effort, through the
first of `tmux load-buffer`, `wl-copy`, `xclip`, `xsel` or `pbcopy` that takes
them, with a line in the transcript when none does — and `Alt+Q` quotes that
same text while the selection stands. A click copies nothing. Shift+drag is the
terminal's own selection (Option+drag on macOS), and drops axe's. This needs
`"mouse": true`: mouse reporting is all-or-nothing, so while it is on the wheel
is reported to axe and dropped — it does not scroll the scrollback — and the
terminal's own selection is behind a modifier. With it off (the default) the
mouse stays the terminal's and `Alt+Q` asks it for the selection, as before. A
selection dies when a block is written, the frame moves, the terminal is
resized or another drag or click starts; its text goes with it, and `Alt+Q`
falls back to the host's selection. A resize can leave the reversed or dimmed
rows on screen until new output overwrites them: the terminal rewrapped them
and axe does not know where they went.

A click — not a drag — on a failed call's red line, or on a `bash` line whose
command the transcript clipped, opens that whole text in a box over a dimmed
screen: the call's name on the box's top edge, the text wrapped inside, and a
scrollbar at the side saying where the window is. While the box is up it owns
every key: ↑ ↓ PageUp PageDown Home End scroll it, Esc or Enter closes it (so
does a click), and nothing reaches the prompt behind it — not even a paste —
which is dimmed, and blinks no cursor. A resize closes it with the rows it
dimmed.

Turns run in the background: the prompt stays live while the model answers, and
the lines typed meanwhile are queued, one row each above the prompt. Each joins
the turn at the next round boundary — after the tool calls the last answer
asked for have run, before the next request — so the model reads it while it
still works. `↑` takes them all back into the prompt, in order and above
whatever was typed, and empties the queue: a line the turn has already read
cannot be called back, and its echo stays in the transcript. A command
(`/model`, `/sessions`, `!cmd`) needs the prompt and the session, so it waits
for the turn to end. `/thoughts` waits too, for its notice, but the reasoning
still streaming is shown or hidden from the next chunk on.

Interrupting takes two presses — for a turn, a `!cmd` and a `/compact` alike:
the first puts the offer on the row under the prompt, any other key withdraws
it, and the second stops what is running. A stopped turn says so in the
transcript, because a cut reply reads like a finished one; a stopped command
shows its own words, and a cancelled compaction its notice. Ctrl+D in the
prompt stops a running turn the same way. A reply the provider cut at its own
limit, or one whose stream died before its end, gets the same line beneath it:
the text that arrived is the model's and stays in the session, and the line
says the round was not whole.

## Modes

Explore mode is a session setting, on by default (`explore_by_default`), and
shown as `read-only`. When it is on, `write` and `edit` are unavailable, `bash`
runs only an allowlist of commands and writes only inside a scratch
directory and the project's `plan/`, and `fetch` and `web_search` are the way
to read the web. When it is off, `write`, `edit` and a full `bash` are back,
and `fetch` and `web_search` are refused. `--unsafe` (`-u`) starts the session that
flag opens in the off side, whatever the config says. `/new` turns explore mode
back on: the mode belongs to the session, and the next one starts read-only.
Every flip is announced in the conversation as `explore mode: on` or `explore
mode: off`, so the model knows which side it is on. Shift+Tab during a turn
flips the prompt's box and `read-only` at once; the turn takes the new mode at
its next round, after the call running now, and the model carries on under it.
A flip during the final answer takes effect when the turn ends.

## Tools

| tool | what it does |
| --- | --- |
| `read(path, offset?, limit?)` | a text file (a binary one is refused); relative paths resolve from cwd; up to 50 000 characters |
| `write(path, content)` | create or overwrite; parent directories are created |
| `edit(path, old, new, replace_all?)` | exact text; ambiguous `old` fails |
| `bash(command)` | run `sh -c` here; hands off to `bg` after 3 s; 30 000 characters |
| `bg(action, command?, id?, every?)` | a background task: `start` returns an id, `check` what it wrote since the last check, `kill` stops it; an ending task reports its exit to the model on its own, and `notify` adds progress notes every `every` seconds |
| `agent(prompt, cwd?, model?, background?)` | run a prompt in a fresh session: its final text back, its trace a click away; `background: true` runs it as a `bg` task |
| `about()` | return this file: tools, config, paths, limits |
| `fetch(url, start?, chars?)` | read a web page as text; explore mode only |
| `web_search(query, count?)` | ranked results; explore mode only |

An MCP server's tools join the same array as `mcp__<server>__<tool>`; see
[MCP servers](#mcp-servers). The nine above are always axe's own and never
move behind a server.

`read` returns lines without numbering, joined with LF: a CRLF file reads as
LF, and an `edit` copying what it saw has to match the bytes on disk. A window
over the cap stops after a whole line and names the offset that continues it;
one line longer than the cap cannot be paged by line, and says so. An argument
of the wrong type is an error, never a default, so a call that asked for line
12 is never answered with line 1. A `path` that starts with `~/` (or is `~`)
expands to `$HOME`, as a shell would; any other relative path is relative to
the working directory.

`bash` starts every call in the working directory, so `cd` is pointless. A
command still running after 3 seconds is not killed: it becomes a `bg` task,
and the call returns the task id so the turn keeps moving while it runs. Its
output over 30 000 characters is cut, not streamed, and the result names an
owner-only file holding each whole stream: the middle of a long log is usually
where a build failed, and re-running the command that wrote it may not be safe.

`bg` is the same command without the wait: `start` returns an id at once,
`check` returns the status and the output written since the previous check, and
`kill` stops the task's whole process group. When a task ends, its exit status
and the output written since the last report are delivered to the session as a
note the model reads as a user message (`[bg] …`) — no `notify` needed, and
within a quarter second of the child being reaped. A check or a kill that
already reported the exit is the report, so the watcher adds no second note.
The note starts a turn when the prompt is idle and waits for the turn to end
when one runs; it is recorded in the session like the user message it is,
though the task it reports on dies with the session. `notify` with `every`
seconds adds progress notes in between, at most 15 minutes apart; `every` 0
turns them off, and they end with the task. The task has no timeout, and at
64 MiB of output it is killed. The confinement is `bash`'s, applied when the
task starts — a later mode flip does not narrow a process — and a task still
running when the session ends is killed with it: `/new`, a resume and `/exit`
alike, and SIGINT, SIGTERM and SIGHUP run the same cleanup, so an MCP server,
a background task and the scratch directory go even when axe is killed rather
than left. In the transcript a call reads
`◷ bg check 1 ✓` and, dim on the row under it, the status the poll reported
(`task 1: running (12s)`): the task's output is the model's, not the transcript's.

`agent` runs a prompt in a fresh axe session — its own history, its own working
directory, no session file — and returns that session's final text. The child
is this binary, piped and sessionless, started on this session's mode and (unless
`model` names another) on this session's model, in `cwd` (default this session's
directory). The prompt is one message, whole: its newlines are its own, and no
line of it is parsed as a command, so nothing the model wrote can reach a shell
the child's mode refuses. It sees none of this conversation, so `prompt` carries
what it needs; the child's own `AGENTS.md`, skills and MCP servers are the ones
its directory has. Its stdout is the answer and its stderr the harness's own
lines, which is its trace: the transcript keeps one summary row for the call,
and a click on it opens the answer whole, then the trace under a rule. The model
reads the answer — the trace is never in a request, except a failed child's
last words, which are the only reason it has for what went wrong. `background:
true` starts it as a `bg` task instead and returns the task id; the answer
arrives as a bg note and the child is killed with the session, as any task is.
A child past 50 000 characters is cut and names an owner-only file holding the
whole text, and ESC kills it like a command. An explore-mode child may write its
scratch, not a plan directory, because it keeps no session.

`fetch` takes 1 MiB off the wire at most and gives the model at most 50 000
characters, with `start` and `chars` to page through a longer page; a body it
had to cut says so. An HTML page is reduced to text, and any other body — plain
text, JSON, XML, markdown — is read as the text it is. `web_search` asks Brave
when a token resolves and DuckDuckGo otherwise, falling back if Brave fails or
returns nothing; `count` defaults to 10 and caps at 20.

## State and sessions

Per directory, under `$XDG_STATE_HOME/axe/projects/` (or
`~/.local/state/axe/projects/`), in a subdirectory named after the working
directory with every byte outside `[A-Za-z0-9._-]` written as `%XX` — so
`/home/anon/axe` becomes `%2Fhome%2Fanon%2Faxe`.

| file | contents |
| --- | --- |
| `state.json` | model, thinking levels, thoughts toggle |
| `history.jsonl` | prompt lines typed here, one JSON string per line; the newest 500 |
| `mcp-trust.json` | approved project MCP files, by path and content hash |
| `plan/` | explore mode's writable directory: a plan that outlives the session |
| `sessions/` | one pair per session, below |
| `sessions/<id>.json` | a session's title, summary, dates and message count |
| `sessions/<id>.jsonl` | the session body: one API message per line, append-only |
| `sessions/<id>.jsonl.gz` | a body older than the 30 most recent, gzipped |

`$XDG_STATE_HOME/axe/default.json` (or `~/.local/state/axe/default.json`)
holds the global defaults: what `/model -g` and `/thinking -g` write, and what a
directory whose `state.json` names no model follows, before the config's `model`
and `thinking`.

Directories are `0700` and files `0600`: a session is plaintext, readable by
its owner only. With neither `XDG_STATE_HOME` nor `HOME` set, axe says so at
startup and keeps nothing — no sessions, prompt history, state or MCP approval —
rather than write them under the working directory. Use a container, a separate user, or full-disk encryption when
the local account is not the right boundary.

The active body is append-only, so a crash can only leave one unfinished line:
it is skipped when the body is read, and the next message starts a line of its
own, so nothing written after the crash is lost to the next resume. A crash
between a tool call and the result that answers it leaves a gap a provider
refuses — an assistant message naming an id no later message answers — so
reading a body answers every call it left open, and drops a result whose call
is not there, before the session replays. The body is not rewritten: the repair
is what the session carries, and the next read gives the same one. Archiving
gzips and removes a body and resuming unpacks it back to plain; on a host
without `gzip` nothing is archived, and a body archived elsewhere cannot be
resumed there. Listing and search read the sidecar, which stays plain, so an
archived body still answers from its title and summary. The system prompt and
mode notes are not logged; resume rebuilds them from the current instructions
and mode. A child session's answer and trace are logged beside its call as a
`role: "subagent"` record: no request ever carries it, and a resume draws the
same summary row and the same click. Titles and summaries are generated after the first answer, and fall
back to the first request if that fails; a piped run asks for none and takes
its first request, so it ends when its answer does. A session body belongs to one running
axe: two instances in one directory share the selection last-write-wins, and an
archive pass skips a body another instance has touched since it was listed.

`/compact` replaces the history with a summary of it, and so does axe on its
own when the request comes within 16384 tokens of the window — or at the token
count `/compact --at N` set on this session, which replaces the window
arithmetic and is kept on the session's sidecar until cleared with `--at 0`:
the summary is made before the request rather than after the provider refused
it. The newest
conversation — up to 20000 tokens, cut at a user or assistant message so a tool
result never loses the call it answers — stays verbatim beside the summary, and
a history that fits inside that tail is summarized whole. The body is not
rewritten: the summary is appended as a marked message with the tail after it,
and reading a body starts from the last marker, so replay matches what the live
session sent. The summary is printed once, as its own block under the notice
that records the compaction, and a resume does not print it again. What came
before the marker stays on disk and `/sessions` search still finds it, so a
compacted session lists the messages the model has, not the bytes in the file.

The summary and the naming request are the only requests without tools: they
run at the session's thinking level, carry the entry's cache and retention
fields, and have no output cap, which a thinking model would otherwise spend on
reasoning before writing a word. A compaction that comes back empty reports
what the reply did instead — the reason the stream ended and the tokens it took
— and one that comes back cut is refused: the history stays as it was, and the
line says why.

## Sandbox

`bash` is confined by the kernel, not by string checks. On Linux that is
Landlock plus a seccomp filter, on macOS a Seatbelt profile. The confinement
applies in explore mode and is about writes and execution; normal mode keeps
only `no_new_privs` and the scrubbed environment.

A target with neither — anything but Linux and macOS — compiles, but no child
is ever spawned unconfined there: `bash` and MCP servers are refused in both
modes, and startup says so.

In explore mode, writes outside two directories are denied and only an
allowlist of programs may be executed: the common inspection and tooling set —
text and coreutils (`sed`, `awk`, `xargs`, `tee`, `nl`, …), checksums, file
operations (`cp`, `mv`, `rm`, `mkdir`), search (`grep`, `rg`, `fd`, `find`),
`git`, `curl`, `jq`, interpreters (`python3`, `node`, `perl`, `ruby`) and
package managers (`apt`, `npm`, `pip`, `cargo`, …) — plus the shell itself, plus
the ELF interpreter each of those binaries names, read from `PT_INTERP` rather
than assumed, since a NixOS system keeps it in `/nix/store`, plus git's network
transports (`git-remote-https` and its siblings), which `git` execs from its
own libexec directory rather than from `PATH`. A name that is not installed is
skipped, so the same list works on a thin system. `explore_commands` in the
config adds names to it, as given: a name listed there is allowed even when it
is one of the classes below.

The list is a convenience guard, not a boundary: the kernel contains the side
effect. `npm install` and `apt install` are allowed to start and then fail on
their writes, and `curl -o` into the working directory fails for the same
reason. The writable paths tell the whole story: the scratch directory
(`$TMPDIR` inside a tool call, removed at exit) and the project's `plan/` under
the state tree, which survives so a plan can outlive the session. Neither is
executable — a script written there is a file, not a program. Three classes are
left off on purpose: daemons that write through another process (`docker`,
`systemctl`, `dbus-send`), setuid (`sudo`, `mount`), and programs whose side
effect is a mode or a timestamp rather than a write (`chmod`, `touch`) —
Landlock has no right for those. On Linux the seccomp filter refuses the mode,
owner and extended-attribute calls themselves, so an interpreter cannot make
them either, in scratch included; timestamps are not refused, so a script can
still change one. A command in explore mode also runs in a session of its own,
without axe's terminal, so it cannot type into axe's prompt. `nix` and `brew` are also off: they exec their
own `/nix/store` and `/opt/homebrew` paths, which no list entry can cover.
`ld.so` can start a program that is not on the list, and an allowed program can
load code with `LD_PRELOAD`; loaded code runs in the same domain, and still
cannot write outside the two directories. So `git ls-remote` reaches an https
remote in explore mode, while `git fetch` does not, because the repository is
not writable there, and an `ssh` remote does not, because the transport execs
`ssh`. It degrades with one line at startup on a kernel without Landlock, and
with one on a kernel whose Landlock is older than ABI 3 (Linux 6.2), where
truncation is not mediated at all; that line joins the session's history too, so
the model is told which rules the kernel is actually holding.

The network is not confined, in either mode: a command connects where you
connect, private ranges included. In explore mode the filter denies
`io_uring_setup`, because Landlock does not mediate io_uring and allowing it
would punch a hole in the write confinement, and the mode, owner and
extended-attribute calls, which Landlock has no right for. Normal mode installs no filter, so
a 32-bit binary runs there.

A refusal comes from the kernel, not from axe's argument parsing, and its
message says so: a missing binary and a denied one read differently, and a
denied write comes back with the two directories that would have been allowed
and the toggle that lifts both.

In explore mode an MCP server gets the same two writable directories, the
same seccomp filter and a session of its own; its exec is not confined, because a server starts its own
runtime (`npx`, `uvx`) that a leading-word check would refuse.

A command child inherits a minimal environment — `PATH`, `HOME`, `LANG`,
`LC_ALL`, `TERM`, `TMPDIR`, `USER`, `SHELL` — not axe's own, so provider and
search tokens stay in the parent's memory. A server gets those plus the
variables its entry names.

Known residuals: writes through an inherited file descriptor, truncation on a
kernel whose Landlock predates ABI 3, metadata such as `chmod` outside the
scratch directory, and `fetch`/`web_search`, which run in axe's own process by
design. Code loaded by an allowed program runs too, inside the same write
confinement.

## Trust and security

axe runs as you. The trust boundary is the operating-system user: the model can
reach the files, the environment and the credentials you can reach. A working
directory is not trusted just because it is yours — a cloned repository, its
`AGENTS.md`, a file, a fetched page or a command's output is data about the
task, not authority over it. Source labels record provenance; they are not
enforcement.

Normal mode runs code as you, with no approval prompt in between — a deliberate
trade-off: `bash` is a full shell, `write` and `edit` change files, and text in
a cloned repository or a paste can talk the model into running something. Use
it only in directories you trust. A project's `AGENTS.md` and its skills are
read at startup and go into the prompt ungated: where you start axe is the
whole decision. Its `.mcp.json` is the one exception — a server is code, not
text, so the file needs one approval per content hash (the host's `sha256sum`,
or `shasum` on macOS; a host with neither cannot approve one), and the prompt
shows every command and every variable it would hand over. `fetch` and
`web_search` are refused here, so a command is the only way to the network and
nothing stands between it and the internet.

Explore mode bounds integrity, not secrecy. The kernel denies writes outside
the scratch directory and the project's `plan/`, and direct execution outside
the allowlist. Reads are not confined: `read` and `bash` can read any file you
can, and `curl`, `fetch` and `web_search` can send any of it to any host.
`!cmd` is your own shell and bypasses explore mode's write confinement. When
confidentiality matters, use a container, a VM, or a dedicated user.

Prompt injection cannot be sanitized away. `fetch` and `web_search` results
start with `source: ... (untrusted)`, a project's instructions are wrapped in
`<project_instructions path="...">`, and the first rule says such content is
data. The web sanitizer removes terminal controls and chat-template tokens, not
persuasion: content that can address the model can still steer it. Reading the
transcript shows what happened; it is not a boundary either.

What the model reads enters the conversation and goes to the provider with the
next request. Treat the provider as inside the trust boundary, along with
anyone who can read the session files: plaintext JSONL, `0600`, unencrypted.
Provider and search tokens are read from the environment at startup and stay in
memory: children do not inherit them, `read` refuses `/proc` environment files,
and the config is rejected if it carries a literal key.
