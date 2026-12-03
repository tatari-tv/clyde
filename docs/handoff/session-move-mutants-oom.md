# Handoff: clyde session move, mutation runs that run out of memory

Branch: clyde-session-move

## Next action

Find which `Scan::skip_value` mutant in `session/src/relocate.rs` allocates without bound, and fix that test gap or code path on this branch. Then make the `mutants` run finish green, locally and in CI, without exhausting memory. Run each suspect mutant alone, inside a memory cap:

```bash
systemd-run --user --scope --quiet -p MemoryMax=6G -p MemorySwapMax=0 \
  cargo mutants --workspace --file session/src/relocate.rs --re 'relocate.rs:385:29:' -j 1 --timeout 20 \
  --output <scratch dir>
journalctl -k --since -5min --no-pager | rg 'Killed process'
```

Repeat for `372:44` and `387:28`. The one the kernel kills is the culprit.

**Never run `cargo mutants` or `otto mutants` on ripr without a memory cap.** One uncapped 8-job run filled the machine, and systemd-oomd killed the terminal along with herdr and every agent in it (2026-12-02, 20:17).

## Read first

1. This file
2. `.otto.yml`, the `mutants` task. Its comments define the zero-survivor policy, the `--workspace` requirement and the per-package test scope.
3. `.github/workflows/mutants.yml`. It calls the reusable `tatari-tv/github-actions-public` `mutants.yml@v2.4.2` on `pull_request` and on `push` to `main`.
4. `session/src/relocate.rs`, functions `Scan::skip_value`, `top_level_members`, `Reference::find_in` and `find`
5. `docs/plan/2026-12-02-clyde-session-move.md` (the design, Status: Implemented) and `docs/plan/2026-12-02-clyde-session-move-implementation-notes.md`

## Why this blocks the release

- **The PR:** https://github.com/tatari-tv/clyde/pull/135. Its body carries `Release: rides this PR (v0.28.3)`. All 19 review threads are resolved. Review decision is `REVIEW_REQUIRED`, and GitHub reports it `MERGEABLE`.
- **Merging is not gated on mutants.** `main` has no required status checks, and its rulesets require only the org `security.yaml` workflow. Probe both:
  - `GH_PERSONA=work gh api repos/tatari-tv/clyde/branches/main/protection --jq .required_status_checks` prints `null`
  - `GH_PERSONA=work gh api repos/tatari-tv/clyde/rules/branches/main`
- **Releasing is gated on it.** `mutants.yml` also runs on push to `main`. `bump finish` waits for every check run on the merged commit to be green and fails closed on any red one (`ci_gate` in `~/repos/tatari-tv/bump/src/release/ci.rs`). A red mutants run on the merge commit means no `v0.28.3` tag and no install.
- **CI state on head `1db6840`:** `mutants / shard (0)` and `(1)` died with "The runner has received a shutdown signal", and `mutants / report` failed because 162 of 322 planned mutants have no outcome. The shard deaths match the local memory runaway below, but this is not proven: the runners' memory was not observed. Probe:
  - `GH_PERSONA=work gh pr checks https://github.com/tatari-tv/clyde/pull/135`
  - `GH_PERSONA=work gh api --allow-escape-sequences repos/tatari-tv/clyde/actions/jobs/<job id>/logs | rg -i 'MISSED|TIMEOUT|shutdown'`
- **One survivor CI already reported:** `session/src/project.rs:54:30: replace < with <= in base36`. It needs a biting test.

## What is proven about the runaway

- **Reproduced under a cap at 20:44:41:**
  - Scope `clyde-mutant-repro3` (MemoryMax=12G, no swap, 3 jobs) ran only the `skip_value`/`find`/`find_in`/`top_level_members`/`rewrite_transcript` mutants of `session/src/relocate.rs`.
  - The kernel killed `session-9045cad` (the `session` crate's test binary) at 12.4G anon RSS.
  - The kill stayed inside the scope. The machine kept 77G free.
  - Evidence: `journalctl -k` at 20:44:41, line `Memory cgroup out of memory: Killed process ... (session-9045cad)`.
- **Narrowed, not pinned:** three mutants were running at the kill.
  - `relocate.rs:372:44` (`+=` -> `*=`/`-=` in `skip_value`)
  - `relocate.rs:385:29` (`+=` -> `*=`)
  - `relocate.rs:387:28` (`==` -> `!=`)

  With 3 jobs, the run could not say which one allocated. The single-mutant runs in Next action settle it.
- **Correction to the earlier handoff's guess:** the loops inside `skip_value` and `find_in` only advance an index; they do not allocate. Whatever grows memory must be a caller that pushes each pass (`top_level_members` pushes `members`, `replace_references` pushes into `out`) while a mutated `skip_value` leaves the cursor in place. Confirm before fixing.
- **Fix direction:** a cursor that does not move must fail, not loop. For example, `top_level_members` errors when `skip_value` returns without advancing. That kills the mutant as caught instead of letting it run out of memory, and it hardens the parser. Measure first.

## Uncommitted change on the branch

`.otto.yml`, task `mutants`, written by the previous session and not committed:

- Default `--jobs` lowered from 8 to 4.
- The `cargo mutants` call runs inside `systemd-run --user --scope -p MemoryMax=${MUTANTS_MEMORY_MAX:-32G} -p MemorySwapMax=0`.
- The cap is skipped when `CI` is set or user systemd is unavailable, so **it does not protect the GitHub runners**. CI needs its own bound: a cap inside the reusable workflow, or a code fix that stops the mutant allocating.
- Verified: `otto mutants --help` parses. Not verified: a full capped `otto mutants --diff` run.
- Review it: `git diff .otto.yml`.

## Branch state

- **HEAD:** `1db6840`, pushed to `origin/clyde-session-move`, 40 commits ahead of `main`.
- **Phases 1-5:** `98b8995`, `aec0fe9`, `4358338`, `9f7a863`, `1c51ad1`
- **Implementation audit fold-in:** `d769e51`
- **Version bump to v0.28.3:** `6e79979`
- **CodeRabbit fold-ins:** `c901a77` through `efced34`. Each finding and its fix commit is listed in the implementation notes, under the CodeRabbit section.
- **Mutant-killing tests:** `0dcca0c`, `1db6840`. Both are in `clyde/src/relocate/tests.rs` and `clyde/tests/move.rs`.
- **Local check:** `otto ci` exited 0 on `1db6840`.

## Background state (session-scoped, check before trusting)

- **A release driver may still be waiting** for PR 135 to merge, then running `bump finish`. It died if the session that launched it is gone. Check with `ListAgents`. If it's gone, run `/plan:release` after the merge.
- **The PR watcher (`watch.py`) is not armed.** Re-arm it with `/pr:watch https://github.com/tatari-tv/clyde/pull/135` once you push.
- **Leftover scratch output:** mutation results sit under the previous session's scratchpad (`.../scratchpad/repro*`). Treat them as partial.
- **Leftover `mutants.out/`:** a dir at the repo root from the killed run, ignored by `.gitignore`. It is partial and untrustworthy.

## Still owed after mutants are green

- The Phase 5 picker check by hand: move a throwaway session, then open `/resume` from the target dir and confirm it is listed.
- **Merging is the author's call.** Ping the author only when CI is green, all threads are resolved, and the PR is ready to merge. Do not send progress pings before that.

## Suggested skills

- `pr:watch`, to drive PR 135 back to green after the push
- `plan:release`, after the merge, if the release driver is gone
- `cli-shakedown`, already run: `docs/shakedown-session-move.md`
