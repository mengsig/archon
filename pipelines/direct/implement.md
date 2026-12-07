# {{task.title}}

{{task.brief}}

Work in `{{workspace}}` on `{{branch}}` (based on `{{base_branch}}`) of
`{{repo.name}}`; never touch the operator's checkout at `{{repo.path}}`.
Attempt {{attempt}}: build on what the branch already holds.

{{feedback}}

1. Read contributor guidance and surrounding code. Escalate without committing
   if the fix involves security, concurrency, locking, a migration, a public API
   break, or reaches into dependencies beyond the brief. For security, concurrency, locking, or
   migrations include "re-queue on adaptive". Size alone is no risk.
2. For a visible or measurable change, capture its `before` first, as
   your contract's Summary and evidence section says.
3. Make the smallest change that fully does the task, in the surrounding
   style, with a test where the project tests this area. A
   blocking or deadlock test must fail in seconds, never hang.
4. Run the checks the change affects: the build, the linter or formatter and
   the tests of what you touched. Fix what you broke; report what was broken
   before you. Run the pull-request checks, not the release tier (the
   fast checks where your Checks section says so), once, on the final head,
   in the foreground: never end your turn while a check runs. Capture the
   `after`.
5. Commit on `{{branch}}` under the repository's commit rules and its
   configured git identity; do not push. A commit message, like the
   `pr.body`, names no model or tool: no `Co-Authored-By` or "Generated
   with" line.
6. Start required reviewers. “No sub-agents” and steering restrictions apply
   to work helpers. Delegate with `wait: false` on committed changes. Give
   the base (`{{base_commit}}`) and head commits, changed paths, checks for
   reviewers to read, not rerun, and the verdict your contract shows. First
   review the whole change. In later deltas verify open IDs and trivial
   commits, then glance over the whole change for newly evidenced major
   defects. Paste the contract's reviewer evidence fields and round rules.

Finish with `complete_task`: the `structured` data your contract requires,
`pr.summary` and `evidence` included, and a summary of a few lines: what changed, the checks and their results,
and anything left open.
