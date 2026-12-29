@AGENTS.md

## Claude Code notes

- `AGENTS.md` is the single source of rules for every coding agent; change
  rules there, not here. Keep this file for Claude-only notes.
- Agent worktrees go under `.claude/worktrees/` (gitignored). Never run tests,
  cargo or ruff from the repo root across them by accident.
