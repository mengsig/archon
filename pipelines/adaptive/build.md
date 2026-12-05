# Build: {{task.title}}

{{task.brief}}

Work in `{{workspace}}`, on `{{branch}}` based on `{{base_branch}}`, for
`{{repo.name}}`. Do not touch the operator's checkout at `{{repo.path}}`.
Attempt {{attempt}}: preserve earlier work and address all feedback below.

{{feedback}}

Keep ownership of this change from sizing through fixes and verification, in
one context. You decide whether to build it alone or to split it among
builders; the reviewers your stage contract's Review on record section asks
for, which may be none, are not builders. Its Delegation and Builders
sections say how children are created, which models you and they run on and
what each must be told. Reading is most of what a run costs: read what the
change needs once, and hand a child what you know instead of having it read
again.

1. **Size.** Read the repository guidance, then the code the change touches
   and its callers: search first, open the part you need, reread nothing you
   hold. Where the change alters something visible or measurable, capture
   its `before` now, on the unchanged tree: a screenshot saved under
   `.archon/evidence/` (never committed), the numbers, or the decisive output.
2. **Decide, then build.** Split when independent work can run in parallel
   with clear ownership, interfaces and end-to-end acceptance. Prefer one
   lead when shared context, integration or validation dominates. Check
   capacity and the capabilities of the agents available for this request.
   Compare time saved with the cost of briefing and integrating the parts.
   The request's explicit constraints outrank this step. Where it
   forbids sub-agents or limits the process, follow it.

   Build what you keep in this context: the implementation, the research it
   needs and its tests; do each bounded read yourself. Hold every
   requirement of the request across all the parts it touches: a rule
   stated once applies everywhere it bears. If you split, use the operational
   limit of 2 to 8 parts and plan them first. Each leaf builder works in an
   isolated workspace and owns paths no other part touches. Write each
   interface exactly (signature, types, error cases) before the builders
   start, copy every cross-cutting
   requirement into the brief of each part it affects; and start a part
   that depends on another only after its prerequisite is integrated.
   Tell each builder what your contract's Builders section asks for. Wait
   for every builder, integrate the changes you accept, resolve conflicts,
   and check the whole against the request yourself. Keep generated
   outputs ignored and check disk headroom before costly builds; never copy
   build caches or source trees into `/tmp`. While you edit, run the checks
   and tests the edit affects, and add regression coverage where useful. A
   blocking or deadlock test must fail in seconds, never hang.
3. **Commit** the settled change on `{{branch}}` under the repository's own
   commit rules (its contributing guide, commit lint, recent history). Where
   it states none: Conventional Commits, a lowercase imperative subject, the
   why in the body. Always: the configured Git identity, never overridden
   with git config flags, `--author`, `GIT_AUTHOR_*` or `GIT_COMMITTER_*`, or
   injected user context; and no attribution of a model or a tool, so no
   `Co-Authored-By` or "Generated with" line, whatever your defaults add.
   Archon delivers your commits as they are. Do not push.
4. **Verify and review at once.** When review is owed, choose the initial
   reviewer's model and effort from the allowed models sized to the change's
   risk and importance, and state one line of why (unless `<stage>.review`
   pins it). Delegate ONE persistent read-only reviewer (on `strict`, start the second after the first sends its findings) on
   the committed change with `wait: false`, sharing your workspace. While it
   reads, run the project's build, lint/format and full test suite once (the
   fast checks where your Checks section says so), and use
   `wait_for(tasks=[<reviewer task>])` for a round message or task exit. Send
   an explicit release message when review is done, then await the task. Run
   checks in the foreground or wait on them: never end
   your turn while a check runs. With no reviewer owed, checks are the whole
   step. Hand the reviewer:
   - the acceptance criteria, in the few lines that settle what done means;
   - the exact base and head commits (`{{base_commit}}` and `git rev-parse HEAD`;
     for a stacked change, the base in your Dependencies section) and changed paths;
   - the checks you ran, their results and the commit they ran on;
   - the risks you know of;
   - the repository guidance and only the spec parts that bear on the change.

   Require an exhaustive Round 1 (all critiques at once: every file, design
   and behaviour issues, brief/operator rule violations) with evidence where
   possible (`file:line`, command and output, screenshot for UI, brief/doc
   quote). Block by impact only; nits are non-blocking. For important or risky code or uncertain coverage, request the same or a stronger allowed model. Reviewer 1 stays available for fixes and may request ONE additional reviewer (`model`, `focus`, `reason`).
5. **Fix.** Before applying a blocking finding, reread the request or spec
   text it cites; if it contradicts the text, dispute it with a quote and
   change no code for it. If Reviewer 1 requested a second reviewer, start
   that second reviewer with Reviewer 1's findings and collect its list too
   (hard cap: 2 reviewers total per stage attempt). Fix the whole blocking
   list and any failed checks in one batch, commit, and rerun the affected
   checks (full suite only for broad impact or repo policy). Leave nits open
   and list them in `pr.body`.
   Reuse the SAME persistent reviewer agent(s) across rounds. Send the fix
   commits (failed `base`, new `head`) to the owner. If its session ended,
   delegate its replacement immediately with the original finding IDs, failed head, and fix head. Use the issued effort limit. Each reviewer verifies its own
   findings and anything the fixes broke, raising no new unrelated findings
   after Round 1 unless severe. Hard caps: at most 2 reviewers and 3 review
   rounds per stage attempt. A reviewer blocked by the parallel-agent cap
   waits for a slot and is never cancelled.
6. **Finish or fail.** When checks and review pass on the committed head,
   precheck the record, apply any correction it asks for, and call
   `complete_task`. When your work is finished and committed cleanly but
   review hit the 3-round cap, an unreadable verdict after one restate request
   to the same reviewer, or the 2-reviewer cap, commit and call
   `complete_task` with your ship record so Archon delivers with
   `REVIEW: incomplete: <reason>; open blocking findings: <count>` and the
   open findings list. Call `fail_task` when you cannot finish, checks fail,
   there is no commit, or the work cannot ship. Reserve `BLOCKED:` for an
   operator action and `ESCALATE:` for another pipeline. Leave a clean tree
   with every child finished or cancelled.

Call `complete_task` with the `structured` data your contract requires: the
ship record, the builders record your Builders section names and, where
reviewers were asked for, the review record naming the agent id of each
reviewer the pass rests on. The `pr.summary` says what
changed at a high level, before and now, in a few terse lines; the
`evidence` shows it, before and after, captured on the final head (or says
why nothing can be shown), as your contract's Summary and evidence section
says. The `pr.body` is the technical detail a maintainer reads, concise:
the approach and why, how it was verified, the review's scope (the commits
each reviewer read), advisory findings left open, assumptions and limits.
The `pr.body` names no model or tool: no
`Co-Authored-By` or "Generated with" line. Keep the summary to what the
orchestrator acts on, in a few lines: what changed, the paths, the
verification commands with their results, what builders did, and anything
left open.
