---
description: Run checks, commit the session's files, and push only when asked
argument-hint: "[instructions]"
---
Wrap up the current task. Additional instructions: $ARGUMENTS

Unless the user overrides a step:

1. Run `python tools/check_changes.py` for the checks that match the changed files. Use `--all` when the change crosses crates or touches shared gates. Fix failures before continuing.
2. Re-read the final diff top to bottom as a stranger would.
3. Run `git status` and stage only files you changed in this session with explicit paths. Never use `git add -A` or `git add .`.
4. Commit with format `{feat,fix,docs,refactor,test}[(<scope>)]: <subject>` (scope is the crate or area, omitted for cross-crate changes). No emoji, no Claude co-author.
5. If the work is tied to exactly one GitHub issue, include `closes #<number>` in the commit message. If it is tied to several, stop and ask which one.
6. Push only if the user asked to push; never force push.

Do not post GitHub comments, open PRs, or close issues unless the user asks. Match the repository's `AGENTS.md` rules when they conflict with this template.
