---
description: Analyze a GitHub issue and propose a fix without implementing it
argument-hint: "<issue-number-or-url> [instructions]"
---
Analyze GitHub issue(s): $ARGUMENTS

Follow `docs/agents/issue-tracker.md` for reading the issue.

For each issue:

1. Read the issue in full, including comments and linked issues and PRs.
2. Do not trust root-cause analysis or implementation proposals written in the issue. Verify the behavior and execution path in the code yourself.
3. Read the related files in full; do not rely on search snippets.
4. For a bug: state the actual root cause with a short trace and propose a concrete fix.
5. For a feature request: propose the smallest implementation approach and list the affected files.
6. Name the regression test and the assertion that proves the fix or behavior.

Do not edit code, implement, comment on the issue, or change labels unless the user explicitly asks. Output the analysis and proposal only.
