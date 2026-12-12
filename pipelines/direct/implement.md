# {{task.title}}

{{task.brief}}

Work in `{{workspace}}` on `{{branch}}` (based on `{{base_branch}}`) of
`{{repo.name}}`; never touch the operator's checkout at `{{repo.path}}`.
For absolute paths under `{{repo.path}}` in the brief, use the same relative
paths in your worktree. Make requested repository changes there.
Attempt {{attempt}}: build on what the branch holds past `{{base_commit}}`.

{{feedback}}

Explicit constraints in the request (no sub-agents, no new dependencies,
files not to touch) override this process and your contract's default one.

This is the quick build: you build the change and Archon ships your commits
as a pull request, with no review stage.

1. Read the request and every spec, doc or example it cites, then the
   contributor guidance and affected code. Reread no code you hold; that
   never applies to the request or what it cites. If it needs review or
   turns out risky (security, concurrency, locking, a data migration, a
   public API break, CI) or reaches into code it depends on beyond the task,
   commit nothing and escalate as your contract says, adding "re-queue on
   adaptive" to the error. Size alone is no risk: a large mechanical change
   can stay here.
2. For a visible or measurable change, capture its `before` first, as
   your contract's Summary and evidence section says.
3. Build it alone, or, unless the request forbids sub-agents, split
   independent parts with paths only they touch to workers in isolated
   workspaces where that saves more than briefing them. Integrate the
   changes you accept and check them yourself. Follow local style and cover
   the change with a focused test. A blocking or deadlock test must fail in
   seconds, never hang.
4. Build, lint, format and test affected code. Fix regressions and report prior failures.
5. Self-check before committing: re-read the request and every spec, doc or
   example it cites, rule by rule against your diff and tests; list each rule
   not yet met, fix it and rerun the affected tests.
6. Commit on `{{branch}}` under the repository's commit rules and its
   configured git identity; do not push. A commit message, like the
   `pr.body`, names no model or tool: no `Co-Authored-By` or "Generated
   with" line. Run the pull-request checks, not the release tier (the fast
   checks where your Checks section says so), once, on the final head, in
   the foreground: never end your turn while a check runs. Capture the
   `after`.

Finish with `complete_task`: the `structured` data your contract requires,
`pr.summary` and `evidence` included, no `review` object, and a summary of a
few lines: what changed, check results, what workers did and open issues.
