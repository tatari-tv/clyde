# CLI Shakedown Report: clyde session move

Run 2026-12-02 against the `clyde-session-move` branch build (`clyde v0.28.2-8-gb81fd6c`, `target/release/clyde`, not installed), Claude Code 2.1.335, the operator's own `~/.claude` and `sessions.db`.

The scenario follows a coworker's request: a session started in `platform-infra` that belongs under `backstage`, then `cd backstage && claude --resume <id>`. Claude Code had told them to `cp` the transcript across, which leaves two copies and the old `cwd`. Fixture: two scratch git repos, `git/tatari/platform-infra` and `git/tatari/backstage`, with `tatari-tv/*` origins, plus `personal/notes` with a `scottidler/notes` origin. All sessions moved were throwaway sessions seeded with `claude -p`.

## Summary

| Metric | Count |
|--------|-------|
| Commands discovered | 1 (`session move`) |
| Invocations run | 17 |
| Passed | 17 |
| Failed | 0 |
| Skipped | Release validation (unreleased branch build); interactive `/resume` picker (needs a human) |
| Edge cases | 10 |

## The coworker's flow

| Step | Command | Result |
|---|---|---|
| Seed | `cd platform-infra && claude -p "Remember the token <uuid>..."` | session `e477e4b3`, 60 lines, no `<id>/` |
| Move | `clyde session move e477e4b3-... --to .../backstage` | exit 0, `moved <id> .../platform-infra -> .../backstage` |
| Files | `ls ~/.claude/projects/*/<id>.jsonl` | one copy, under `enc(backstage)`; mtime kept (17:20) |
| cwd rewrite | `jq -r 'select(.cwd)\|.cwd'` | 38/38 top-level `cwd` = backstage |
| Catalog | `sessions` row | `cwd` backstage, `repo` `tatari-tv/backstage`, `repo_source` `git-origin`, `archived` 0, `transcript_path` under `enc(backstage)` |
| Resume | `cd backstage && claude -p --resume <id> "What token..."` | same session id, token returned; one copy, grew 60 -> 75 under `enc(backstage)` |
| clyde resume | `clyde session resume <id> --no-reindex` with a stub `claude` on PATH | `stub cwd=.../backstage args=--resume <id>` |

A second session with a subagent (`973ec8c2`, `<id>/subagents/agent-*.jsonl` + `.meta.json`) moved the same way:

- The whole `<id>/` tree moved; the source had nothing left.
- `.meta.json` was byte-identical (sha256 prefix `d6822422c53e8611` before and after).
- The subagent transcript's 37 top-level `cwd` values were rewritten.
- `claude -p --resume` from backstage answered `PELICAN` with the same session id.

## Edge cases

| Case | Command | Exit | Output |
|---|---|---|---|
| Already there | `move <id> --to .../backstage` | 0 | `already in .../backstage` |
| Missing `--to` | `move` | 2 | clap usage: `--to <DIR>` required |
| Nonexistent `--to` | `move <id> --to .../nope` | 1 | `--to ... is not an existing directory` |
| Ambiguous prefix | `move e4 --to ...` | 1 | `"e4" is ambiguous (10 sessions share that id prefix); pass a longer prefix` |
| Unmatched id-shaped | `move deadbeef --to ...` | 1 | `no session matches "deadbeef"`, no text search |
| Text query, one hit, no TTY | `move remember the token d63269e4 --to ... < /dev/null` | 1 | prints the candidate, then `1 session matches; pass an id` |
| Cross-scope | `move <id> --to .../personal/notes` | 1 | `the session is work (by GitOrigin) and the target is personal (by GitOrigin)` |
| Project-dir override | `CLAUDE_CODE_PROJECT_DIR_NAME=x move ...` | 1 | `Claude Code would not file the session under the project dir clyde computes` |
| Occupied destination | plant `enc(backstage)/<id>.jsonl`, then move | 1 | `... already exists`; source untouched |
| Live session | `claude -p --resume <id>` running a 40s sleep, then move | 1 | `session is live: pid 3150345 (.../sessions/3150345.json) has it open; close it first` |
| After the live writer exits | same move, lazy reindex on | 0 | moved; all 76 top-level `cwd` values (including the live run's appends) rewritten |
| Symlinked `--to` | `move e477e4b3 --to pi-link` (link to platform-infra) | 0 | filed under `enc(platform-infra)`, no `pi-link` dir created |
| Relative `--to` | `cd backstage && move 973ec8c2 --to ../platform-infra` | 0 | filed under `enc(platform-infra)` |

Every refusal left the transcript where it was.

## Failures and bugs

None in `session move`.

## Observations

- **Not rewritten, by design (non-goals):** nested `git_state.cwd`, `serverClassifierContext.live_cwd`, `attachment.snapshot.workingDirectory`, tool output, and Claude Code's background-task paths under its temp dir (`<tmp>/<enc(cwd)>/<id>/tasks/*.output`). The last one has the same shape as a self-reference but lives outside `projects/`, so the rewrite correctly leaves it alone. None of them affected resume.
- **Text-query refusal prints the candidate as JSON** when stdout is not a TTY, the same TTY-detect output as `resume`. Readable enough; noted because the refusal line comes after a 40-line JSON block.
- **Prefix moves announce first:** `→ moving e477e4b3  backstage:main  <title>` goes to stderr before the `moved` line, so a reader sees what was picked.
- **Unrelated tool bug:** `rkvr rmrf` on a directory whose name starts with `-` (every Claude Code project dir) fails with `tar: invalid option -- 'e'`. It passes the basename to `tar` without `--` or `./`. The cleanup here archived the files inside the dirs instead.

## Not covered

- **Interactive `/resume` picker:** needs a human at the picker. The transcript sits in the target's project dir, which is the dir the picker lists. The listing itself was not observed.
- **Release validation:** the branch is not released; the binary was built from the branch head.
