---
name: review-round
description: Run a review round in axe. Use when the user says run reviews, run a review round, run the next review, or when review results in reviews/results/ need triaging one by one.
---

# Run a review round

Paths below are relative to the repository root, not to this skill's
directory.

`reviews/` holds one concern-scoped brief per review plus `progress.md`, the
queue. A round's reports land in `reviews/results/`, one file per brief, named
after the brief (`reviews/results/<brief>.md`); the directory is gitignored.
The common review contract lives here; briefs define only their scope and
checks, so do not reintroduce it into a brief.

## 0. The mode

A round writes `reviews/results/`, so it needs writing tools: if the latest
mode note says explore mode is on, tell the user `/explore off` and stop. A
review itself never changes the tree — the child writes its report file and
nothing else.

## 1. Route on `reviews/results/`

Inspect that directory first and pick one path:

- It holds `.md` files — the round already ran. Do **not** start a new one: the
  next step is triage, one result at a time (§3). Name the results in
  `progress.md` order and wait for the user to pick one (or take the first).
- It is absent or empty — run the round (§2).
- It is empty and every entry in `reviews/progress.md` is checked: the round is
  complete. Start a new round only when the user asks: bump the round number in
  the heading and uncheck every box.

## 2. Run the round — one child per brief, in parallel

Read `reviews/progress.md`. Every entry with `[ ]`, top to bottom, is due — if
the user did not narrow the set, take all of them. Read each linked brief in
full.

Spawn one `agent` per brief, all in **one** tool block so they run at the same
time, each on this session's cwd and mode. A child sees none of this
conversation, so its prompt carries everything:

1. The brief's path (`reviews/<brief>.md`) and: read it in full and do what it
   says — it names the files and checks for its concern.
2. The contract in §2.1, verbatim.
3. The write: put the whole report in `reviews/results/<brief>.md` (exactly the
   brief's filename) and change no other file.
4. The reply: the verdict line and the finding counts, and nothing else.

Wait for all children to finish, report their verdict lines, and stop for
triage (§3).

### 2.1 The common review contract (goes into every child prompt)

- The whole repo is yours. `INTERNAL.md` ships through `about` and is the
  user-facing contract; `AGENTS.md` records the invariants a change must not
  break. Treat both as the map, but verify the code; a doc/code mismatch is
  itself a finding, so say which side is wrong.
- Do not modify any file but your report. Read, run only commands that change
  nothing in the tree. A check that needs a live run which writes something (a
  build, a test, a binary that keeps state) is named in the report as the exact
  `!cmd` for the user's shell; one that writes only under `$TMPDIR` may run.
- Every finding needs `file:line` (both sides where applicable), the invariant
  or contract it violates, and a concrete failure scenario (inputs → wrong
  outcome, or what breaks or degrades). No style nits and no speculation; drop a
  concern that is demonstrably handled elsewhere. A brief's per-finding
  paragraph adds the evidence and symptoms its concern needs to these fields;
  it never replaces them.
- For every required check in the brief, state whether it holds everywhere or
  where it breaks.
- Report findings by severity (critical / major / minor), most severe first,
  then the checks verified clean.
- End with a **Summary** that splits the findings by what the review can and
  cannot decide alone — never a mixed list:
  - *Confident fixes* — one line per finding: what changes, where, in a
    sentence or two.
  - *Needs your input* — one block per finding, in this order:
    1. The problem in plain language, two or three sentences, for a reader who
       is not deep in the code: what goes wrong for the user if nothing changes,
       and why it costs.
    2. Two or three concrete options, numbered, the recommended one first and
       marked `(recommended)`, each with a line on what it costs or buys.
- Close with one verdict line: `No findings.`, `All findings objectively
  fixable — no input needed.`, or `Input needed — N finding(s); questions
  above.` Describe fixes, no patch code.
- If a claim needs a measurement or a run a review cannot make, say so and give
  the exact `!` command; never guess a number.
- Say at the top which mode held the review read-only (explore or normal).

## 3. Triage one result

Read `reviews/results/<brief>.md` in full and present it. Then, only after the
user asks:

1. Implement the confirmed findings only; do not invent speculative changes.
2. Add a regression test for every behavioral fix, at the layer that owns it:
   a unit test when the logic is pure, a `harness.py` scenario when only the
   terminal or the sandbox shows it.
3. Run the gate the change needs: `cargo fmt --check`, `cargo clippy
   --all-targets -- -D warnings`, `cargo test --locked`, plus the relevant
   `./harness.py` scenarios when the change touches the screen, tools, sandbox,
   session resume, compaction, or MCP.
4. Tick the review's `[x]` entry in `reviews/progress.md` and delete
   `reviews/results/<brief>.md` — only after the fixes and checks pass.
5. Use the `ship` skill for the version bump, flake lock, docs sync, and
   commit. Do not duplicate its steps. The commit subject is imperative and
   names the concern, matching the repo's history: `Close <concern> review
   findings`.
6. If any question is still unanswered, do not tick, do not commit, and do not
   delete the result; report what remains and wait.

When the review had no findings, or the user declines every finding, there is
nothing to fix or ship: once the user confirms, tick the entry, delete the
result file, and commit `reviews/progress.md` alone as
`Close <concern> review, no findings to fix`, with no version bump. Otherwise
the entry stays unchecked and the next round repeats this review.
