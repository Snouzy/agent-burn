# Claude Code Source

Default data directories:

- `~/.config/claude/projects/`
- `~/.claude/projects/`

`CLAUDE_CONFIG_DIR` can specify one path or comma-separated multiple paths. Data from valid directories is combined.

File shape:

```text
projects/{project}/{sessionId}/{file}.jsonl
projects/{project}/{sessionId}.jsonl
```

`projects/` is scanned recursively, so both nested session directories and legacy flat JSONL files can be loaded.

Sidechain entries:

- Claude Code may write `isSidechain: true` entries for isolated sidechain
  conversations such as `/btw` `aside_question` logs under `subagents/`. See
  the Claude Code
  [side questions documentation](https://code.claude.com/docs/en/interactive-mode#side-questions-with-btw).
- These files can replay parent conversation messages with the same message ID
  but a different request ID, including the parent cache-read usage.
- agent-burn keeps the parent entry and drops the replayed sidechain copy when at
  least one duplicate carries `isSidechain: true`. Distinct sidechain responses
  with their own message IDs are still counted.
- This behavior fixes the overcounting reported in
  [#913](https://github.com/Melvynx/agent-burn/issues/913).

The term `session` has two meanings in this codebase:

- Session report grouping uses project directories.
- For nested files, session reports derive `sessionId` from the session directory name.
- True Claude Code session ID may also appear in each JSONL entry's `sessionId` field.

Malformed JSONL lines are skipped during parsing.

Log cache:

- Daily loads (`summary`, `harness claude`) keep a SQLite cache of each file's
  raw scan (`cache.rs`, `scan.rs`, `loader.rs`), keyed by path, size, and
  mtime. Unchanged files are not read; files that grew are scanned from the
  end of their last complete line, after checking that the bytes before it
  are unchanged; other files are scanned again; deleted files are pruned.
- Scans hold raw data only (timestamps, cwd changes, touched paths, tokens,
  model, ids, sidechain flag, `costUSD` bits). Costs, dates, and repository
  roots are derived on every run, so pricing, `--timezone`, and new
  repositories always apply.
- `AGENT_BURN_CACHE_DIR` overrides the cache folder and `AGENT_BURN_NO_CACHE=1`
  disables it. Any cache failure falls back to parsing the files. Bump
  `CACHE_VERSION` in `cache.rs` when the scan format or its parsing changes.

Live `summary --value --json` can include `claudeAccount`. Agent Burn reads
`https://api.anthropic.com/api/oauth/usage` with the signed-in Claude Code
OAuth token. The parser accepts the modern `limits` array (`session`,
`weekly_all`, `weekly_scoped`) and the older top-level `five_hour` /
`seven_day` windows, plus `extra_usage` or `spend` credits. `--offline`
omits the account object.

With several accounts managed by claude-swap, live `summary --value --json`
also includes `claudeAccounts`, read from `cswap list --json` (`accounts.rs`).
cswap serves its own cached readings, so this adds no request to the
rate-limited usage endpoint. Agent Burn asks that endpoint at most once per run.
