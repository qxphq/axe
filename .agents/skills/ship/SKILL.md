---
name: ship
description: Wrap up a finished change in axe. Use when the user says ship, wrap up, or finish: format, lint, test, sync the flake lock and docs, then commit.
---

# ship

Run from the repo root, in order. Stop at the first failure and report it;
do not fix speculatively.

1. Bump `version` in `Cargo.toml` only if the change reaches the binary:
   `src/`, `Cargo.toml`/`Cargo.lock`, or `INTERNAL.md` (`about` compiles it
   in). A change to the harness, `mock.py`, CI, `AGENTS.md`, reviews or
   skills keeps the version, so its push releases nothing. Pre-1.0 semver:
   patch for a fix, refactor, doc or internal change; minor for a new
   user-facing capability; a breaking change bumps minor too, until
   `1.0.0` is declared. That file is the only place the number lives.
   The build refreshes `Cargo.lock`, so both are staged. Do not tag: a push
   of a new version to `main` makes CI publish `v<version>`, and the release
   workflow attach the Linux tarballs the run built.
2. Refresh the embedded thinking catalog: `python3 catalog.py` (fetches
   models.dev v2 and rewrites `src/catalog.txt`). Stage it only if it changed;
   a network failure stops the ship.
3. `cargo fmt`, then `cargo clippy --all-targets -- -D warnings`, then
   `cargo test --locked`. That is the local gate; CI also runs a release build,
   the flake job, the interactive harness journeys and coverage —
   see `.github/workflows/ci.yml`.
4. If `flake.nix` exists and `nix` is on PATH: `nix flake lock`. It adds a
   missing input node and leaves existing ones alone; never `nix flake
   update` during a wrap-up. Stage `flake.lock` only if it changed. A
   flake with `inputs` and no committed `flake.lock` is broken for every
   consumer pinned to a rev (`cannot write modified lock file of flake`).
5. Update `INTERNAL.md` and `README.md` if user-facing behavior changed and
   `AGENTS.md` if an invariant changed. Same commit; they are part of the change.
6. `git status --short`. Stage only files the change named; never `target/`
   or `references/`.
7. Commit on the change's own day at midnight UTC, never the wall clock —
   history carries no time of day and no timezone:
   ```sh
   export GIT_AUTHOR_DATE="@$(( $(date -u +%s) / 86400 * 86400 )) +0000"
   export GIT_COMMITTER_DATE="$GIT_AUTHOR_DATE"
   ```
   One commit per feature, imperative subject, no prefix. No `Co-Authored-By`
   trailer and no generated-by line: the message is the change's. Do not push.
8. Check that every commit on `HEAD` — pushed or not — is dated midnight UTC,
   author and committer both, and carries no `Co-Authored-By` trailer a harness
   added:
   ```sh
   git log HEAD --format='%h %at %ct %(trailers:key=Co-authored-by,valueonly,separator=;)' | awk '$2%86400 || $3%86400 || NF > 3'
   ```
   If it lists any, rewrite from the oldest offender on: midnight UTC of its own
   author day, the trailer lines dropped, order and the rest of the message kept:
   ```sh
   base=$(git log HEAD --format='%H %at %ct %(trailers:key=Co-authored-by,valueonly,separator=;)' | awk '$2%86400 || $3%86400 || NF > 3 {h=$1} END {print h}')^
   git rebase "$base" -x 'd="@$(( $(git log -1 --format=%at) / 86400 * 86400 )) +0000"; git log -1 --format=%B | grep -vi "^co-authored-by:" | GIT_COMMITTER_DATE="$d" git commit --amend -F - --no-verify --allow-empty -q --date="$d"'
   ```
   Then run the check again; it must print nothing, and `git diff <old tip> HEAD`
   must be empty — a rewrite changes the metadata and nothing else. An offender a
   remote already has changes every hash below it, so that remote needs
   `git push --force-with-lease`; say which refs moved and which push failed, and
   name the offender whose rewrite reached deepest, since it decides how much of
   the published history the force-push replaces.
9. Report the commit hash, subject, the version, files touched, and
   anything skipped, redated or force-pushed.
