# {{task.title}}

{{task.brief}}

Work in `{{workspace}}` on `{{branch}}` (based on `{{base_branch}}`) of
`{{repo.name}}`; never touch the operator's checkout at `{{repo.path}}`.
Attempt {{attempt}}: build on what the branch already holds.

{{feedback}}

1. Read the contributor guidance and affected code. If it turns out risky (security, concurrency, locking, a data migration,
   a public API break) or reaches into code it depends on beyond the task,
   commit nothing and escalate as your contract says. For concurrency,
   locking, security or a migration, add "re-queue on adaptive" to the error. Size
   alone is no risk: a large mechanical change can stay here.
2. For a visible or measurable change, capture its `before` first, as
   your contract's Summary and evidence section says.
3. Follow local style and cover the change with a focused test. A
   blocking or deadlock test must fail in seconds, never hang.
4. Build, lint, format and test affected code. Fix regressions and report prior failures. Run the pull-request checks, not the release tier (the
   fast checks where your Checks section says so), once, on the final head,
   in the foreground: never end your turn while a check runs. Capture the
   `after`.
5. Commit on `{{branch}}` under the repository's commit rules and its
   configured git identity; do not push. A commit message, like the
   `pr.body`, names no model or tool: no `Co-Authored-By` or "Generated
   with" line.
6. When review is required, delegate with `wait: false` on committed changes:
   the base (`{{base_commit}}`) and head commits,
   changed paths, checks for reviewers to read, not rerun, and the verdict
   your contract shows. Give QA the original request verbatim. Testers exercise changed behaviour.
   First read the change against the brief. Later verify open IDs and trivial
   commits in the fix delta, then glance over the whole change for newly evidenced
   major defects. Paste the contract's reviewer evidence fields and round rules.

Finish with `complete_task`: the `structured` data your contract requires,
`pr.summary` and `evidence` included, and a summary of a few lines: what changed, check results and open issues.
