# {{task.title}}

{{task.brief}}

Work in `{{workspace}}` on `{{branch}}` (based on `{{base_branch}}`) of
`{{repo.name}}`; never touch the operator's checkout at `{{repo.path}}`.
Attempt {{attempt}}: build on what the branch already holds.

{{feedback}}

1. Read the repository's contributor guidance and the code the change
   touches. If the change's potential impact calls for a lead who can
   coordinate fixes and verification, escalate before committing and include
   "re-queue on adaptive" in the error. Escalate work outside the request's scope
   as your contract says.
2. For a visible or measurable change, capture its `before` first, as
   your contract's Summary and evidence section says.
3. Make the smallest change that fully does the task, in the surrounding
   style, with a test where the project tests this area. A
   blocking or deadlock test must fail in seconds, never hang.
4. Run the checks the change affects: the build, the linter or formatter and
   the tests of what you touched. Fix what you broke; report what was broken
   before you. Run the full check (the fast checks where your Checks
   section says so) once, on the final head, in the foreground: never end
   your turn while a check runs. Capture the `after`.
5. Commit on `{{branch}}` under the repository's commit rules and its
   configured git identity; do not push. A commit message, like the
   `pr.body`, names no model or tool: no `Co-Authored-By` or "Generated
   with" line.
6. When review is owed, choose the reviewer's model and effort from allowed
   models (1-line why) unless `<stage>.review` pins it. Delegate ONE persistent
   read-only reviewer (on `strict`, start the second after the first sends its findings) with `wait: false` on committed work:
   the base (`{{base_commit}}`) and head commits, paths, checks, and your contract's verdict form.
   Require exhaustive Round 1 with evidence; block by impact only. If Reviewer 1
   requests ONE extra reviewer, pass Reviewer 1's findings (max 2 reviewers, 3
   rounds). Fix the whole list, commit, and reuse the SAME reviewer(s) via
   `send_message`. If the owner has ended, delegate its replacement with the failed head, fix head, and open IDs. On a cap or unreadable verdict after one restate, complete
   with your ship record so Archon delivers `REVIEW: incomplete`.

Finish with `complete_task`: the `structured` data your contract requires,
`pr.summary` and `evidence` included, and a summary of a few lines: what changed, the checks and their results,
and anything left open.
