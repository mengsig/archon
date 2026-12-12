# Build: {{task.title}}

{{task.brief}}

Work in `{{workspace}}`, on `{{branch}}` based on `{{base_branch}}`, for
`{{repo.name}}`. Do not touch the operator's checkout at `{{repo.path}}`.
For absolute paths under `{{repo.path}}` in the brief, use the same relative
paths in your worktree. Make requested repository changes there.
Attempt {{attempt}}: preserve earlier work and address all feedback below.

{{feedback}}

Explicit constraints in the request (for example no sub-agents, no new
dependencies, files not to touch) override this process and your contract's
default process: follow them wherever a step below says otherwise.

Keep ownership of this change from sizing through fixes and verification.
The Delegation section of your stage contract says how children are created;
its Review on record section, which you need once you have committed, says
how many reviewers this item needs, which may be none. Run that many however
small the change: Archon refuses a record without them and resumes the stage
to run them. Reading is most of what a run
costs: read code once, and hand a child what you know instead of having it
read again. This never applies to the request or what it cites.

1. **Size.** Read the request and every spec, doc or example it cites, then
   the repository guidance, then the code the change touches and its
   callers: search first, open the part you need, reread no code you hold.
   Where the change alters something visible or measurable, capture
   its `before` now, on the unchanged tree: a screenshot saved under
   `.archon/evidence/` (never committed), the numbers, or the decisive output.
2. **Delegate what pays,** unless the request forbids sub-agents or workers:
   then build alone and delegate only the reviewers your contract asks for. A
   worker is for an independent deliverable with explicit interfaces and
   paths it alone owns, when running it beside your own work saves more than
   briefing it, integrating it and the reading it repeats. Often that is no
   worker. Do a bounded local read yourself instead of sending a child to
   research it. Use leaf workers unless a bounded subproblem benefits from
   another level allowed by the contract; each works in an isolated
   workspace. Give each child the model and effort its own task needs, and
   tell it never to touch the operator's checkout at `{{repo.path}}` and to
   map brief paths under that root to the same relative paths in its worktree.
   Keep generated outputs ignored, except those the request asks for: commit
   these. Check disk headroom before costly builds; never copy build caches or
   source trees into `/tmp`.
3. **Integrate.** Wait for every worker, integrate the changes you accept
   and resolve conflicts yourself. While you edit, run the checks and tests
   the edit affects, and add regression coverage where useful. A blocking or
   deadlock test must fail in seconds, never hang.
4. **Self-check before committing.** Re-read the request and every spec, doc
   or example it cites, whatever you already read, rule by rule against your
   diff and tests; list each rule not yet met, fix it and rerun the affected
   tests. Only then commit.
5. **Commit** the settled change on `{{branch}}` under the repository's own
   commit rules (its contributing guide, commit lint, recent history). Where
   it states none: Conventional Commits, a lowercase imperative subject, the
   why in the body. Always: the configured Git identity, never overridden
   with git config flags, `--author`, `GIT_AUTHOR_*` or `GIT_COMMITTER_*`, or
   injected user context; and no attribution of a model or a tool, so no
   `Co-Authored-By` or "Generated with" line, whatever your defaults add.
   Archon delivers your commits as they are. Do not push.
6. **Verify and review at once.** Delegate the reviewers your contract asks
   for on the committed change with `wait: false`: each a fresh leaf that
   reads the committed change, alone, preferably on a model other than your
   own where the policy allows; they never see each other's findings. While
   they read, run the project's build, lint/format and pull-request test
   tier once, never its release tier (the fast checks where your Checks
   section says so), and follow your contract's `wait_for` rule. Run it in
   the foreground or wait on it: never end your turn while a check runs.
   With no reviewer asked for, that run is the whole of this step. Hand a
   reviewer the acceptance criteria (for QA, the original request verbatim),
   the exact base and head commits (`{{base_commit}}` and `git rev-parse
   HEAD`; for a change stacked on another item's branch, the base your
   contract's Dependencies section defines), the changed paths, the checks
   you ran with their results and commit, which the reviewer reads and does
   not rerun, and the risks you know of. Choose its effort yourself, never
   below one your contract names: medium for ordinary risk, high where the
   change's risk is medium or more, security or an invariant is at stake, or
   the brief asks for depth. Paste the contract's reviewer evidence fields,
   round rules and verdict into every assignment. Pass on your contract's
   bounds for reviewers and its blocking class: only blocking findings fail;
   the rest are follow-ups.
7. **Fix.** Fix blocking findings and failed checks yourself while context is
   warm, in new commits, and rerun the checks the fix affects. Run the
   pull-request tier again only for a fix whose broad impact you can name, or
   where the project's policy demands it; never because a tree that passed
   was committed. A second look is owed after a failed verdict and for any
   commit after a pass: Archon delivers only commits a passing reviewer read,
   so batch fixes. Only the first whole-change read takes as many reviewers
   as your contract asks. Each re-review verifies the fix delta and listed
   trivial commits, given every open ID and its original evidence. No new
   whole-change read is owed once coverage holds; any missing one starts at
   the merge base. Run any review the precheck names as missing. If the
   operator adds scope while a review runs, let it finish and have the whole
   change read again with the addition. After three reviewed heads, end the
   loop and submit the ship record with any open findings listed in
   `pr.body`. Settle disputed findings with evidence.
8. **Finish or fail.** When checks and review pass on the committed head,
   precheck the record and complete the task. Before the round cap, an
   unresolved blocking finding fails via `fail_task`. A failed check or a
   required review you could not run also fails via `fail_task`. Advice left
   open fails nothing. Leave a clean working tree, with every child finished
   or cancelled.

Call `complete_task` with the `structured` data your contract requires: the
ship record and, where reviewers were asked for, the review record naming the
agent id of each reviewer the pass rests on, with `pr.summary`, `pr.body` and
`evidence`, captured on the final head, as its Summary and evidence section
says. The `pr.body` also names
the commits each reviewer read and the follow-ups left open, and names no
model or tool: no `Co-Authored-By` or "Generated with" line. Keep the summary
to a few lines: what changed, the verification commands with their results,
what workers did, and anything left open.
