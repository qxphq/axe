//! The piped contract, from outside the process.
//!
//! Without a terminal, stdout is the model's text and what a line explicitly
//! asked for; the harness's own account of a turn — a tool call, a notice —
//! goes to stderr, so `axe < prompts 2>/dev/null` is the answers alone. Both
//! sinks write with `print!`/`eprintln!`, so only a child process can see the
//! split: this test runs the binary against a loopback mock.
//!
//! It also pins the two early answers: `--version` and `--help` need no config
//! and no network.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// A scratch directory named for the test, emptied first: the binary under test
/// is the child, so the process id is not enough.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("axe-piped-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory");
    dir
}

/// The env a piped run needs to keep its config and state in `dir`.
fn envs(dir: &Path) -> Vec<(&'static str, PathBuf)> {
    vec![
        ("HOME", dir.to_path_buf()),
        ("XDG_CONFIG_HOME", dir.join("config")),
        ("XDG_STATE_HOME", dir.join("state")),
    ]
}

/// A config with the one loopback provider and the model, under `dir`.
fn write_config(dir: &Path, port: u16) {
    let config = dir.join("config/axe");
    std::fs::create_dir_all(&config).expect("config dir");
    std::fs::write(
        config.join("config.json"),
        format!(
            "{{\"providers\":{{\"m\":{{\"base_url\":\"http://127.0.0.1:{port}/v1\"}}}},\"model\":\"m/m\"}}"
        ),
    )
    .expect("config");
}

/// A path as the binary will see it: symlinked temp roots resolve differently.
fn canonical(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// An SSE body carrying one chunk and the stream's own terminator.
fn sse(delta: &str, finish: &str) -> String {
    let chunk = format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{delta},\"finish_reason\":{finish}}}]}}\n\n"
    );
    format!("{chunk}data: [DONE]\n\n")
}

/// One request off the wire: its head and its body.
fn read_request(stream: &mut TcpStream) -> (String, String) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = stream.read(&mut chunk).unwrap_or(0);
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&raw).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let want = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if body.len() >= want {
                return (head.to_string(), body.to_string());
            }
        }
    }
    (String::new(), String::new())
}

fn answer(stream: &mut TcpStream, body: &str, content_type: &str) {
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes());
    let _ = stream.flush();
}

/// A provider on loopback: a model list, then one tool call for a request whose
/// last message is the user's, and the answer for a request that carries the
/// tool's result.
fn provider() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("loopback addr").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (head, body) = read_request(&mut stream);
            if head.starts_with("GET /v1/models") {
                answer(
                    &mut stream,
                    "{\"data\":[{\"id\":\"m\",\"context_length\":200000}]}",
                    "application/json",
                );
            } else if body.contains("\"role\":\"tool\"") {
                answer(
                    &mut stream,
                    &sse("{\"content\":\"the answer\"}", "null"),
                    "text/event-stream",
                );
            } else {
                let call = sse(
                    "{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"notes.txt\\\"}\"}}]}",
                    "\"tool_calls\"",
                );
                answer(&mut stream, &call, "text/event-stream");
            }
        }
    });
    port
}

/// A provider that says which mode the request's messages announce: the mode
/// is a note in the history, and `--unsafe` is what decides the first one.
fn mode_provider() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("loopback addr").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (head, body) = read_request(&mut stream);
            if head.starts_with("GET /v1/models") {
                answer(
                    &mut stream,
                    "{\"data\":[{\"id\":\"m\",\"context_length\":200000}]}",
                    "application/json",
                );
            } else {
                // The note is a message of its own; the built-in prompt names
                // both modes in one paragraph, so the opening quote counts.
                let note = "\"content\":\"explore mode: ";
                let text = if body.contains(&format!("{note}off")) {
                    "mode: off"
                } else if body.contains(&format!("{note}on")) {
                    "mode: on"
                } else {
                    "mode: none"
                };
                answer(
                    &mut stream,
                    &sse(&format!("{{\"content\":\"{text}\"}}"), "null"),
                    "text/event-stream",
                );
            }
        }
    });
    port
}

/// Run the binary with a piped stdin and a bounded wait: a test that hangs is a
/// test that fails, not a job that never finishes.
fn run(dir: &Path, args: &[&str], input: Option<&str>, envs: &[(&str, PathBuf)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_axe"));
    command
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in envs {
        command.env(name, value);
    }
    let mut child = command.spawn().expect("spawn axe");
    if let Some(input) = input {
        // A child that failed before reading (a `-C` directory that is not
        // there, an argument it refused) has closed its stdin already; the
        // exit status and stderr carry that failure, not the pipe to it.
        if let Err(e) = child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(input.as_bytes())
        {
            assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "write stdin: {e}");
        }
    }
    drop(child.stdin.take());
    let start = Instant::now();
    while child.try_wait().expect("wait").is_none() {
        if start.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            panic!("axe did not finish in 30s");
        }
        thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().expect("output")
}

#[test]
fn without_a_terminal_the_answer_is_stdout_and_the_tool_call_is_stderr() {
    let dir = scratch("split");
    let port = provider();
    write_config(&dir, port);
    std::fs::write(dir.join("notes.txt"), "hello\n").expect("notes");

    let out = run(&dir, &[], Some("read notes.txt\n"), &envs(&dir));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    // The answer is the stdout text, and nothing else is.
    assert!(stdout.contains("the answer"), "{stdout:?}");
    assert!(!stdout.contains("read("), "a call on stdout: {stdout:?}");
    // The call is the harness's account of the turn: stderr.
    assert!(stderr.contains("read(notes.txt)"), "{stderr:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_piped_turn_with_thoughts_on_reports_the_duration_on_stderr() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("loopback addr").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (head, _) = read_request(&mut stream);
            if head.starts_with("GET /v1/models") {
                answer(
                    &mut stream,
                    "{\"data\":[{\"id\":\"m\",\"context_length\":200000}]}",
                    "application/json",
                );
            } else {
                let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"hmm\"}}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"the answer\"}}]}\n\n\
data: [DONE]\n\n";
                answer(&mut stream, body, "text/event-stream");
            }
        }
    });
    let dir = scratch("thoughts");
    write_config(&dir, port);
    let out = run(&dir, &[], Some("/thoughts\nask\n"), &envs(&dir));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    // The answer is still the only thing on stdout, and no thought text is.
    assert!(stdout.contains("the answer"), "{stdout:?}");
    assert!(
        !stdout.contains("hmm"),
        "reasoning text on stdout: {stdout:?}"
    );
    // The toggle says the user wants to see the model think: in a pipe the
    // cost stands in for the thought, on stderr with the harness's lines.
    assert!(stderr.contains("Thought ("), "stderr: {stderr:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A provider that records the headers of each chat request: the session
/// header must carry the session id, once per request, the same both rounds.
#[test]
fn a_session_header_carries_the_session_id_on_every_request() {
    use std::sync::{Arc, Mutex};
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("loopback addr").port();
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (head, body) = read_request(&mut stream);
            if head.starts_with("GET /v1/models") {
                answer(
                    &mut stream,
                    "{\"data\":[{\"id\":\"m\",\"context_length\":200000}]}",
                    "application/json",
                );
                continue;
            }
            log.lock().unwrap().push(head);
            if body.contains("\"role\":\"tool\"") {
                answer(
                    &mut stream,
                    &sse("{\"content\":\"the answer\"}", "null"),
                    "text/event-stream",
                );
            } else {
                let call = sse(
                    "{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"notes.txt\\\"}\"}}]}",
                    "\"tool_calls\"",
                );
                answer(&mut stream, &call, "text/event-stream");
            }
        }
    });
    let dir = scratch("session-header");
    let config = dir.join("config/axe");
    std::fs::create_dir_all(&config).expect("config dir");
    std::fs::write(
        config.join("config.json"),
        format!(
            "{{\"providers\":{{\"m\":{{\"base_url\":\"http://127.0.0.1:{port}/v1\",\"session_header\":\"x-session-id\"}}}},\"model\":\"m/m\"}}"
        ),
    )
    .expect("config");
    std::fs::write(dir.join("notes.txt"), "hello\n").expect("notes");
    let out = run(&dir, &[], Some("read notes.txt\n"), &envs(&dir));
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let heads = seen.lock().unwrap();
    assert_eq!(heads.len(), 2, "two rounds");
    let mut ids = Vec::new();
    for head in heads.iter() {
        let lines: Vec<&str> = head
            .lines()
            .filter(|line| line.to_ascii_lowercase().starts_with("x-session-id:"))
            .collect();
        assert_eq!(lines.len(), 1, "the header appears once: {head}");
        ids.push(lines[0].split_once(':').unwrap().1.trim().to_string());
    }
    assert!(!ids[0].is_empty());
    assert_eq!(ids[0], ids[1], "the same session id across the rounds");
    drop(heads);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unsafe_starts_the_session_on_the_writing_side_of_the_mode() {
    let dir = scratch("unsafe");
    let port = mode_provider();
    write_config(&dir, port);
    let envs: [(&str, PathBuf); 3] = [
        ("HOME", dir.clone()),
        ("XDG_CONFIG_HOME", dir.join("config")),
        ("XDG_STATE_HOME", dir.join("state")),
    ];
    // Without the flag the session is explore mode, on the config's default.
    let out = run(&dir, &[], Some("hi\n"), &envs);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(stdout.contains("mode: on"), "{stdout:?}");
    // `--unsafe` and its shortcut start the session the other way round,
    // whatever the config's `explore_by_default` says — here, the default
    // `true`.
    for flag in ["--unsafe", "-u"] {
        let out = run(&dir, &[flag], Some("hi\n"), &envs);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{flag}: {stderr}");
        assert!(stdout.contains("mode: off"), "{flag}: {stdout:?}");
    }
    // The config still decides a run that names no flag.
    let config = dir.join("config/axe");
    std::fs::write(
        config.join("config.json"),
        format!("{{\"providers\":{{\"m\":{{\"base_url\":\"http://127.0.0.1:{port}/v1\"}}}},\"model\":\"m/m\",\"explore_by_default\":false}}"),
    )
    .expect("config");
    let out = run(&dir, &[], Some("hi\n"), &envs);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(stdout.contains("mode: off"), "{stdout:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn version_and_help_answer_before_the_config_or_the_network() {
    // A home with no config at all: both must answer without one.
    let dir = scratch("version");
    for (flag, want) in [
        ("--version", format!("axe {}", env!("CARGO_PKG_VERSION"))),
        ("--help", "usage: axe".to_string()),
    ] {
        let out = run(
            &dir,
            &[flag],
            None,
            &[
                ("HOME", dir.clone()),
                ("XDG_CONFIG_HOME", dir.join("config")),
                ("XDG_STATE_HOME", dir.join("state")),
            ],
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{flag}: {stderr}");
        assert!(stdout.contains(&want), "{flag}: {stdout:?}");
        assert!(!stderr.contains("config"), "{flag}: {stderr:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A piped run is over when its answer is: no second request names the
/// session, and the sidecar takes the first request as its title.
#[test]
fn a_piped_run_asks_once_and_takes_its_first_request_as_the_title() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let dir = scratch("naming");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("loopback addr").port();
    let chats = Arc::new(AtomicUsize::new(0));
    let counted = chats.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (head, _) = read_request(&mut stream);
            if head.starts_with("GET /v1/models") {
                answer(
                    &mut stream,
                    "{\"data\":[{\"id\":\"m\",\"context_length\":200000}]}",
                    "application/json",
                );
            } else {
                counted.fetch_add(1, Ordering::SeqCst);
                answer(
                    &mut stream,
                    &sse("{\"content\":\"done\"}", "null"),
                    "text/event-stream",
                );
            }
        }
    });
    write_config(&dir, port);
    let out = run(&dir, &[], Some("tidy the notes\n"), &envs(&dir));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        chats.load(Ordering::SeqCst),
        1,
        "only the turn's own request"
    );

    let projects = dir.join("state/axe/projects");
    let project = std::fs::read_dir(&projects)
        .expect("projects")
        .next()
        .expect("one")
        .expect("entry");
    let sidecar = std::fs::read_dir(project.path().join("sessions"))
        .expect("sessions")
        .flatten()
        .find(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .expect("a sidecar");
    let meta = std::fs::read_to_string(sidecar.path()).expect("sidecar");
    assert!(meta.contains("\"title\": \"tidy the notes\""), "{meta}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The working directory a session is in, as the system prompt names it: the
/// child runs in `sub`, so its requests say so.
fn working_dir_of(body: &str) -> Option<String> {
    let at = body.find("Working directory: ")? + "Working directory: ".len();
    let rest = &body[at..];
    // The prompt is a JSON string: its newline is an escape, not a newline.
    let end = rest.find(['\\', '"'])?;
    Some(rest[..end].to_string())
}

/// A parent's reply that blocks on a child `agent` task: a child is a `bg`
/// task, so the answer is read off the task, never off the call that started it.
fn bg_wait(id: usize) -> String {
    sse(
        &format!(
            "{{\"tool_calls\":[{{\"index\":0,\"id\":\"w{id}\",\"type\":\"function\",\"function\":{{\"name\":\"bg\",\"arguments\":\"{{\\\"action\\\":\\\"wait\\\",\\\"id\\\":{id}}}\"}}}}]}}"
        ),
        "\"tool_calls\"",
    )
}

/// A provider for a parent session whose model calls `agent`, and a child
/// session in `sub/` that runs a tool call of its own before answering. Every
/// chat body it was sent is recorded, so the test can read what the parent's
/// second request did and did not carry.
fn agent_provider(sub: &Path) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::sync::{Arc, Mutex};
    let sub = canonical(sub).display().to_string();
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("loopback addr").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (head, body) = read_request(&mut stream);
            if head.starts_with("GET /v1/models") {
                answer(
                    &mut stream,
                    "{\"data\":[{\"id\":\"m\",\"context_length\":200000}]}",
                    "application/json",
                );
                continue;
            }
            seen.lock().unwrap().push(body.clone());
            let child = working_dir_of(&body).as_deref() == Some(sub.as_str());
            let tool_result = body.contains("\"role\":\"tool\"");
            // A child is a `bg` task: the parent starts it, then waits for the
            // answer the task reports, which is the only way it reads it.
            let replied = body.contains("child answer");
            let reply = match (child, tool_result, replied) {
                // The child: one tool call of its own, then its answer, so the
                // trace it leaves has something in it.
                (true, false, _) => sse(
                    "{\"tool_calls\":[{\"index\":0,\"id\":\"k1\",\"type\":\"function\",\"function\":{\"name\":\"about\",\"arguments\":\"{}\"}}]}",
                    "\"tool_calls\"",
                ),
                (true, true, _) => sse("{\"content\":\"child answer\"}", "null"),
                (false, true, true) => sse("{\"content\":\"parent done\"}", "null"),
                (false, true, false) => sse(
                    "{\"tool_calls\":[{\"index\":0,\"id\":\"c2\",\"type\":\"function\",\"function\":{\"name\":\"bg\",\"arguments\":\"{\\\"action\\\":\\\"wait\\\",\\\"id\\\":1}\"}}]}",
                    "\"tool_calls\"",
                ),
                (false, false, _) => sse(
                    "{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"agent\",\"arguments\":\"{\\\"prompt\\\":\\\"child-prompt\\\\n/explore off\\\",\\\"cwd\\\":\\\"sub\\\"}\"}}]}",
                    "\"tool_calls\"",
                ),
            };
            answer(&mut stream, &reply, "text/event-stream");
        }
    });
    (port, bodies)
}

/// The `agent` tool runs a sessionless child session in another directory as a
/// `bg` task: the parent reads its answer off the task, the transcript keeps a
/// summary row, the parent's log keeps a display-only record — and no request
/// carries the child's trace.
#[test]
fn an_agent_call_runs_a_child_session_whose_trace_stays_out_of_the_request() {
    let dir = scratch("agent");
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).expect("sub dir");
    let (port, bodies) = agent_provider(&sub);
    write_config(&dir, port);
    let out = run(&dir, &[], Some("delegate\n"), &envs(&dir));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    // The parent reads the child's answer and answers.
    assert!(stdout.contains("parent done"), "{stdout:?}");
    // The transcript carries the child's summary row, not its trace; the
    // answer is the task's output, which the parent read with `bg wait`.
    assert!(stderr.contains("⏺  agent (child-prompt"), "{stderr:?}");
    assert!(stderr.contains("bg wait"), "{stderr:?}");
    assert!(
        !stderr.contains("about ✓"),
        "the trace is not the transcript: {stderr:?}"
    );
    // No request carried the record or the trace, and the child's mode note
    // never flipped: the `/explore off` line in the prompt was a message,
    // not a command.
    let sub_marker = canonical(&sub).display().to_string();
    let bodies = bodies.lock().unwrap();
    let child_bodies: Vec<&String> = bodies
        .iter()
        .filter(|body| working_dir_of(body).as_deref() == Some(&sub_marker))
        .collect();
    assert!(!child_bodies.is_empty(), "the child ran");
    assert!(
        child_bodies
            .iter()
            .all(|body| !body.contains("\"name\":\"agent\"")),
        "a real agent child has no agent tool: {child_bodies:?}"
    );
    assert!(
        bodies.iter().any(|body| {
            working_dir_of(body).as_deref() != Some(&sub_marker)
                && body.contains("\"name\":\"agent\"")
        }),
        "the command-line parent keeps the agent tool"
    );
    assert!(
        child_bodies
            .iter()
            .all(|body| body.contains("explore mode: on")),
        "the child stayed on its parent's mode"
    );
    let parent_last = bodies
        .iter()
        .rev()
        .find(|body| {
            working_dir_of(body).as_deref() != Some(&*canonical(&sub).display().to_string())
        })
        .expect("the parent's second request");
    assert!(
        parent_last.contains("child answer"),
        "the answer is the result"
    );
    assert!(!parent_last.contains("\"subagent\""), "{parent_last}");
    assert!(!parent_last.contains("about ✓"), "{parent_last}");
    drop(bodies);
    // The child left no session: one project directory, the parent's.
    let projects = dir.join("state/axe/projects");
    let listed: Vec<_> = std::fs::read_dir(&projects)
        .expect("projects")
        .flatten()
        .collect();
    assert_eq!(listed.len(), 1, "{listed:?}");
    // The parent's body keeps the trace as its own record, beside the call.
    let sessions = listed[0].path().join("sessions");
    let body = std::fs::read_dir(&sessions)
        .expect("sessions")
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .expect("a body");
    let body = std::fs::read_to_string(body).expect("body");
    assert!(body.contains("\"role\":\"subagent\""), "{body}");
    assert!(body.contains("child answer"), "{body}");
    assert!(!body.contains("about ✓"), "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The thinking level is handed over, not re-derived in the child: it runs the
/// level this session settled on, and a level the call names rides over it. A
/// child in another directory has state of its own to answer from, which is
/// exactly what the hand-over is for.
#[test]
fn a_thinking_level_is_handed_to_the_child_and_a_call_can_name_another() {
    use std::sync::{Arc, Mutex};
    let dir = scratch("thinking");
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).expect("sub dir");
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let sub_marker = canonical(&sub).display().to_string();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("loopback addr").port();
    thread::spawn(move || {
        let mut parent = 0usize;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (head, body) = read_request(&mut stream);
            if head.starts_with("GET /v1/models") {
                answer(
                    &mut stream,
                    "{\"data\":[{\"id\":\"m\",\"context_length\":200000}]}",
                    "application/json",
                );
                continue;
            }
            seen.lock().unwrap().push(body.clone());
            // Two children, each answering its own prompt; the parent asks for
            // one without a level and one with. A body alone cannot tell the
            // two apart — a parent's history carries the child's prompt — so
            // the directory does. A child is a `bg` task, so each start is
            // followed by the `bg wait` that reads its answer.
            let reply = if working_dir_of(&body).as_deref() == Some(sub_marker.as_str()) {
                let answer = if body.contains("kid-one") {
                    "one"
                } else {
                    "two"
                };
                sse(&format!("{{\"content\":\"{answer}\"}}"), "null")
            } else {
                parent += 1;
                match parent {
                    2 => bg_wait(1),
                    // This child with a level named.
                    3 => sse(
                        "{\"tool_calls\":[{\"index\":0,\"id\":\"c2\",\"type\":\"function\",\"function\":{\"name\":\"agent\",\"arguments\":\"{\\\"prompt\\\":\\\"kid-two\\\",\\\"cwd\\\":\\\"sub\\\",\\\"thinking\\\":\\\"high\\\"}\"}}]}",
                        "\"tool_calls\"",
                    ),
                    4 => bg_wait(2),
                    5 => sse("{\"content\":\"done\"}", "null"),
                    _ => sse(
                        "{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"agent\",\"arguments\":\"{\\\"prompt\\\":\\\"kid-one\\\",\\\"cwd\\\":\\\"sub\\\"}\"}}]}",
                        "\"tool_calls\"",
                    ),
                }
            };
            answer(&mut stream, &reply, "text/event-stream");
        }
    });
    let config = dir.join("config/axe");
    std::fs::create_dir_all(&config).expect("config dir");
    std::fs::write(
        config.join("config.json"),
        format!(
            "{{\"providers\":{{\"m\":{{\"base_url\":\"http://127.0.0.1:{port}/v1\",\"thinking\":{{\"high\":{{\"reasoning_effort\":\"high\"}},\"low\":{{\"reasoning_effort\":\"low\"}}}}}}}},\"model\":\"m/m\",\"thinking\":{{\"m/m\":\"low\"}}}}"
        ),
    )
    .expect("config");
    let env = [
        ("HOME", dir.clone()),
        ("XDG_CONFIG_HOME", dir.join("config")),
        ("XDG_STATE_HOME", dir.join("state")),
    ];
    // The child's directory pins a level of its own: what a hand-over has to
    // win against, and what the config's `low` for `m/m` cannot decide, since
    // the child's spec is the same.
    let pinned = run(&dir, &["-C", "sub"], Some("/thinking high\n"), &env);
    assert!(
        pinned.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&pinned.stderr)
    );
    let out = run(&dir, &["--no-session"], Some("delegate\n"), &env);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(stdout.contains("done"), "{stdout:?}");
    let bodies = bodies.lock().unwrap();
    let level_of = |prompt: &str| {
        bodies
            .iter()
            .find(|body| {
                working_dir_of(body).as_deref() == Some(&*canonical(&sub).display().to_string())
                    && body.contains(prompt)
            })
            .cloned()
            .unwrap_or_else(|| panic!("no request for {prompt}"))
    };
    assert!(
        level_of("kid-one").contains("\"reasoning_effort\":\"low\""),
        "the child without a level runs this session's, not its directory's"
    );
    assert!(
        level_of("kid-two").contains("\"reasoning_effort\":\"high\""),
        "the level the call names wins"
    );
    drop(bodies);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A hand-over after a model switch: the level the catalog settles a model to
/// is the level the child runs. The state and the config answer `None` for a
/// model nobody pinned, and the shape's default comes after them — a hand-over
/// taken before that settle hands the child nothing, and the child then answers
/// from its own directory instead.
#[test]
fn a_model_switch_hands_the_settled_level_to_the_child() {
    use std::sync::{Arc, Mutex};
    let dir = scratch("switch");
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).expect("sub dir");
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let sub_marker = canonical(&sub).display().to_string();
    let marker = sub_marker.clone();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("loopback addr").port();
    thread::spawn(move || {
        let mut parent = 0usize;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (head, body) = read_request(&mut stream);
            if head.starts_with("GET /v1/models") {
                answer(
                    &mut stream,
                    "{\"data\":[{\"id\":\"deepseek-v4-pro\",\"context_length\":200000},{\"id\":\"deepseek-flash\",\"context_length\":200000}]}",
                    "application/json",
                );
                continue;
            }
            seen.lock().unwrap().push(body.clone());
            let reply = if working_dir_of(&body).as_deref() == Some(marker.as_str()) {
                sse("{\"content\":\"one\"}", "null")
            } else {
                parent += 1;
                match parent {
                    2 => bg_wait(1),
                    3 => sse("{\"content\":\"done\"}", "null"),
                    _ => sse(
                        "{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"agent\",\"arguments\":\"{\\\"prompt\\\":\\\"kid\\\",\\\"cwd\\\":\\\"sub\\\"}\"}}]}",
                        "\"tool_calls\"",
                    ),
                }
            };
            answer(&mut stream, &reply, "text/event-stream");
        }
    });
    let config = dir.join("config/axe");
    std::fs::create_dir_all(&config).expect("config dir");
    // A provider with no `thinking` table of its own: the embedded catalog is
    // the only ladder, and `deepseek-flash`'s default is `high`.
    std::fs::write(
        config.join("config.json"),
        format!(
            "{{\"providers\":{{\"deepseek\":{{\"base_url\":\"http://127.0.0.1:{port}/v1\"}}}},\"model\":\"deepseek/deepseek-v4-pro\"}}"
        ),
    )
    .expect("config");
    let env = [
        ("HOME", dir.clone()),
        ("XDG_CONFIG_HOME", dir.join("config")),
        ("XDG_STATE_HOME", dir.join("state")),
    ];
    // The child's directory pins a level of its own, which is what a hand-over
    // that handed nothing would fall back to.
    let pinned = run(
        &dir,
        &["-C", "sub", "-m", "deepseek/deepseek-flash"],
        Some("/thinking low\n"),
        &env,
    );
    assert!(
        pinned.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&pinned.stderr)
    );
    let out = run(
        &dir,
        &[],
        Some("/model deepseek/deepseek-flash\ndelegate\n"),
        &env,
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(stdout.contains("done"), "{stdout:?}");
    let bodies = bodies.lock().unwrap();
    let child = bodies
        .iter()
        .find(|body| working_dir_of(body).as_deref() == Some(sub_marker.as_str()))
        .cloned()
        .expect("the child ran");
    assert!(
        child.contains("\"reasoning_effort\":\"high\""),
        "the child runs the level the switch settled, not its directory's pin"
    );
    drop(bodies);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `-C`, `-m` and `--no-session`: the child session's own flags. The directory
/// is the session's, the model overrides the config's seed, and nothing is
/// written under the state tree.
#[test]
fn the_child_flags_set_the_directory_the_model_and_leave_no_session() {
    use std::sync::{Arc, Mutex};
    let dir = scratch("flags");
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).expect("sub dir");
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("loopback addr").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (head, body) = read_request(&mut stream);
            if head.starts_with("GET /v1/models") {
                answer(
                    &mut stream,
                    "{\"data\":[{\"id\":\"m\",\"context_length\":200000},{\"id\":\"other\",\"context_length\":200000}]}",
                    "application/json",
                );
            } else {
                seen.lock().unwrap().push(body);
                answer(
                    &mut stream,
                    &sse("{\"content\":\"here\"}", "null"),
                    "text/event-stream",
                );
            }
        }
    });
    let config = dir.join("config/axe");
    std::fs::create_dir_all(&config).expect("config dir");
    std::fs::write(
        config.join("config.json"),
        format!(
            "{{\"providers\":{{\"m\":{{\"base_url\":\"http://127.0.0.1:{port}/v1\",\"thinking\":{{\"high\":{{\"reasoning_effort\":\"high\"}},\"low\":{{\"reasoning_effort\":\"low\"}}}}}}}},\"model\":\"m/m\"}}"
        ),
    )
    .expect("config");
    let out = run(
        &dir,
        &[
            "-C",
            "sub",
            "-m",
            "m/other",
            "--thinking",
            "high",
            "--no-session",
        ],
        Some("hi\n"),
        &envs(&dir),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(stdout.contains("here"), "{stdout:?}");
    let body = bodies.lock().unwrap().pop().expect("one request");
    let canonical = canonical(&sub);
    assert_eq!(
        working_dir_of(&body).as_deref(),
        Some(&*canonical.display().to_string()),
        "the session's directory is -C's"
    );
    assert!(
        body.contains("\"model\":\"other\""),
        "-m wins over the config: {body}"
    );
    assert!(
        body.contains("\"reasoning_effort\":\"high\""),
        "--thinking is the level the request carries: {body}"
    );
    assert!(
        !dir.join("state/axe/projects").exists(),
        "--no-session wrote under the state tree"
    );
    // A directory that is not there is named, and nothing runs.
    let out = run(&dir, &["-C", "missing"], Some("hi\n"), &envs(&dir));
    assert!(!out.status.success(), "a missing -C directory must not run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("-C missing"), "{stderr:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--prompt` is one request and one message: its newlines are its own, no
/// line of it is parsed as a command (so `!cmd` cannot reach a shell the mode
/// refuses), and the answer on stdout ends the process.
#[test]
fn a_prompt_flag_is_one_message_no_line_of_it_a_command() {
    use std::sync::{Arc, Mutex};
    let dir = scratch("prompt");
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("loopback addr").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (head, body) = read_request(&mut stream);
            if head.starts_with("GET /v1/models") {
                answer(
                    &mut stream,
                    "{\"data\":[{\"id\":\"m\",\"context_length\":200000}]}",
                    "application/json",
                );
            } else {
                seen.lock().unwrap().push(body);
                answer(
                    &mut stream,
                    &sse("{\"content\":\"the answer\"}", "null"),
                    "text/event-stream",
                );
            }
        }
    });
    let config = dir.join("config/axe");
    std::fs::create_dir_all(&config).expect("config dir");
    std::fs::write(
        config.join("config.json"),
        format!("{{\"providers\":{{\"m\":{{\"base_url\":\"http://127.0.0.1:{port}/v1\"}}}},\"model\":\"m/m\",\"explore_by_default\":true}}"),
    )
    .expect("config");
    let prompt = "line one\n!touch pwned\n/explore off\nline four";
    let out = run(
        &dir,
        &["--no-session", "--prompt", prompt],
        None,
        &envs(&dir),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(stdout.contains("the answer"), "{stdout:?}");
    // One request, and its user message is the prompt whole.
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1, "one request, one answer");
    // The prompt is one user message: its text appears once in the request.
    assert_eq!(
        bodies[0].matches("line one").count(),
        1,
        "the prompt whole, once"
    );
    for line in ["line one", "!touch pwned", "/explore off", "line four"] {
        assert!(bodies[0].contains(line), "the whole prompt: {line}");
    }
    assert!(
        bodies[0].contains("explore mode: on"),
        "a `/explore off` line is text, not a command"
    );
    drop(bodies);
    // Nothing ran: no `!cmd` shell line, no file it would have made.
    assert!(!dir.join("pwned").exists(), "the !cmd line did not run");
    assert!(
        !stderr.contains("▷"),
        "no shell line was echoed: {stderr:?}"
    );
    assert!(
        !dir.join("state/axe/projects").exists(),
        "--no-session wrote under the state tree"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--subagents false` cannot recurse: its request has no `agent` schema, and
/// a provider's forged call gets a refusal rather than another process.
#[test]
fn disabled_subagents_cannot_spawn_an_agent() {
    let dir = scratch("agent-recursion");
    let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("loopback addr").port();
    thread::spawn(move || {
        let mut round = 0;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (head, body) = read_request(&mut stream);
            if head.starts_with("GET /v1/models") {
                answer(
                    &mut stream,
                    "{\"data\":[{\"id\":\"m\",\"context_length\":200000}]}",
                    "application/json",
                );
                continue;
            }
            seen.lock().unwrap().push(body.clone());
            round += 1;
            let reply = if round == 1 {
                sse(
                    "{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"agent\",\"arguments\":\"{\\\"prompt\\\":\\\"again\\\"}\"}}]}",
                    "\"tool_calls\"",
                )
            } else {
                sse("{\"content\":\"refused\"}", "null")
            };
            answer(&mut stream, &reply, "text/event-stream");
        }
    });
    write_config(&dir, port);
    let out = run(
        &dir,
        &["--no-session", "--subagents", "false", "--prompt", "review"],
        None,
        &envs(&dir),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(
        stderr.contains("subagents are disabled for this session"),
        "{stderr:?}"
    );
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert!(!bodies[0].contains("\"name\":\"agent\""), "{bodies:?}");
    assert!(
        bodies[1].contains("subagents are disabled for this session"),
        "{bodies:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The two mode flags name opposite modes: naming both is an error, not a
/// session that silently picks one.
#[test]
fn naming_both_mode_flags_is_refused() {
    let dir = scratch("modes");
    let out = run(&dir, &["--unsafe", "--explore"], None, &envs(&dir));
    assert!(!out.status.success(), "both flags must not run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--unsafe and --explore"), "{stderr:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
