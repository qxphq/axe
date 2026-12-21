<div align="center">
<pre>
 ▄▄▄  ▄▄ ▄▄ ▄▄▄▄▄
██▀██ ▀█▄█▀ ██▄▄ 
██▀██ ██ ██ ██▄▄▄
</pre>
</div>

<p align="center">
  <strong>A tiny coding agent in Rust: one binary, one terminal REPL, any OpenAI-compatible server</strong>
</p>

<p align="center">
  <a href="https://github.com/qxphq/axe/releases/latest"><img src="https://img.shields.io/github/v/release/qxphq/axe?color=black&label=release" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/rust-stable-b7410e.svg?logo=rust&logoColor=white" alt="Rust: stable"></a>
  <a href="#design"><img src="https://img.shields.io/badge/dependencies-7-lightgrey.svg" alt="Dependencies: 7"></a>
  <a href="#install"><img src="https://img.shields.io/badge/platform-Linux_%7C_macOS-333333.svg?logo=linux&logoColor=white" alt="Platforms: Linux and macOS"></a>
</p>

<p align="center">
  <a href="#install">Install</a> &middot;
  <a href="#quickstart">Quickstart</a> &middot;
  <a href="#features">Features</a> &middot;
  <a href="#modes">Modes</a> &middot;
  <a href="#design">Design</a> &middot;
  <a href="INTERNAL.md">Manual</a> &middot;
  <a href="LICENSE">License</a>
</p>

---

axe is a coding agent for the terminal you already have. It talks to any
OpenAI-compatible `chat/completions` endpoint, edits files through a handful of
dumb tools, and confines a read-only session with the kernel. It does not
compete in features with your shell, your tools or your OS.

## Features

- 🪶 **One binary, seven dependencies** — no runtime, no daemon, no Node.
- 💬 **A scrolling REPL** that draws its own transcript: the wheel scrolls it, a
  drag selects and copies, and a click opens a call's whole text under its row.
- 🔌 **Provider-agnostic** — DeepSeek, OpenCode Go, Fireworks or any endpoint
  you describe, by config only, never by code path.
- 🧰 **Nine tools** — `read`, `write`, `edit`, `bash`, `bg`, `agent`, `about`,
  `fetch`, `web_search` — plus whatever [MCP](https://modelcontextprotocol.io)
  servers you add.
- 🔒 **Explore mode**, the default: the writing tools are gone, `bash` runs an
  allowlist and is write-confined by Landlock (Linux) or Seatbelt (macOS).
- 📚 **Instructions and skills** — `AGENTS.md`, `SKILL.md` skills, and a
  built-in prompt that keeps a stable, cacheable prefix.
- 🗂️ **Sessions** — append-only JSONL per directory, searchable, compactive,
  resumable, `0600`.
- 🔔 **Notifications** — bell or OSC when a long turn ends, inside tmux too.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/qxphq/axe/main/install.sh | sh
```

Fetches the latest release, checks its sha256, installs to `~/.local/bin`
(`AXE_INSTALL_DIR` overrides). Static x86_64 and aarch64 Linux, and Apple
Silicon and Intel macOS.

On NixOS, the flake instead:

```sh
nix profile add --no-write-lock-file github:qxphq/axe#default
```

It builds from source and wraps what a confined `bash` needs: `sh`, `git`,
`gzip`, `kill`, `sha256sum`, `rg`, `fd`.

From source, with [stable Rust](https://rustup.rs):

```sh
git clone https://github.com/qxphq/axe && cd axe && cargo build --release
```

## Quickstart

```sh
axe              # a session in this directory
axe --unsafe     # -u: start with write, edit and a full bash
axe < prompts    # no terminal: one request per line, answers on stdout
```

The first start in a terminal asks which providers to add and writes
`~/.config/axe/config.json`; their keys are only ever read from the
environment. `/help` lists the commands and keys, `/model` and `/thinking` pick
the model and its reasoning level, Shift+Tab flips the mode.

| flag | what it does |
| --- | --- |
| `-C DIR` | run the session in `DIR` |
| `-m MODEL` | start on `provider/id`, over the saved state and the config |
| `--explore` / `--unsafe` | name the starting mode, whatever the config says |
| `--prompt TEXT` | one request, answer on stdout, then exit |
| `--no-session` | keep no session file and nothing under the state tree |

## Modes

Sessions start in sandboxed **explore mode** (`read-only`): `write` and `edit` 
are unavailable, `bash` runs only an allowlist of commands and writes only to a
scratch directory and the project's `plan/`, and `fetch` / `web_search` are the
way to read the web. With explore mode off, the writing tools and a full `bash`
are back and the web tools are refused. `--unsafe` starts off-side, `/new`
turns it back on.

> [!WARNING]
> There are no approval prompts in normal mode: `bash` is your shell, and text
> in a cloned repository can steer the model. Use it in directories you trust.
> Explore mode bounds writes and exec, not reads, and the network is
> unconfined in both modes.

## Design

Seven dependencies, no runtime: `serde_json`, `rustls` + `webpki-roots`,
`ratatui` + `unicode-width`, `pulldown-cmark` and `libc`. Crypto, terminal
drawing, markdown and syscalls are not hand-rolled; compression is the host's
`gzip`.

The system prompt states the current working directory, what the current mode
allows, and a short list of rules. Tool descriptions live in the API's `tools`
array, so the prefix stays byte-identical between requests and the provider can
cache it.

The model gets nine tools: `read`, `write`, `edit`, `bash`, `bg`, `agent`,
`about`, `fetch` and `web_search`, plus MCP servers' own. There is no `glob`,
`grep` or `list`; `bash` with `rg` and `fd` covers those. Confinement is in the
kernel, never a leading-word check: Landlock plus seccomp on Linux, Seatbelt on
macOS.

## Documentation

[`INTERNAL.md`](INTERNAL.md) is the manual — tools, modes, config keys, state,
limits and how `bash` is confined — and the binary embeds that exact text as
its `about` tool. Keys and slash commands are listed in `/help` inside a
session. [`AGENTS.md`](AGENTS.md) holds the invariants a change must not
break.

## License

[MIT](LICENSE).
