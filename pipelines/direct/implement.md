# {{task.title}}

{{task.brief}}

Work in `{{workspace}}` on `{{branch}}` (based on `{{base_branch}}`) of
`{{repo.name}}`; never touch the operator's checkout at `{{repo.path}}`.
Attempt {{attempt}}: build on what the branch already holds.

{{feedback}}

1. Read the repository's contributor guidance and the code the change
   touches. If it turns out risky (security, concurrency, locking, a data migration,
   a public API break) or reaches into code it depends on beyond the task,
   commit nothing and escalate as your contract says. For concurrency,
   locking, security or a migration, add "re-queue on adaptive" to the error. Size
   alone is no risk: a large mechanical change can stay here.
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
6. When review is required, delegate with `wait: false` on committed changes:
   the base (`{{base_commit}}`) and head commits,
   changed paths, the checks you ran and the verdict your contract shows,
   each reviewer at medium effort or higher whatever your own, told to
   read the whole change, probe the requested behaviour, and return every finding
   in one verdict. Apply your contract's command bounds and blocking class.
   For a fix, send one reviewer the fix mandate with the open IDs and what each
   requires, the original request for reference, and the first head for paired
   evidence. Use the contract's fix review order. Any missing whole-change
   review starts from the merge base.
   Dispute, as your contract says, a blocker the text it cites refutes; give
   the re-reviewer the quote that supports the dispute.

Finish with `complete_task`: the `structured` data your contract requires,
`pr.summary` and `evidence` included, and a summary of a few lines: what changed, the checks and their results,
and anything left open.
