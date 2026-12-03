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
2. **Decide, then build.** Build it yourself by default: one lead holding the
   whole request builds most changes best, multi-file and multi-module ones
   included. Split only when all of these hold: the change is large; its
   parts are independent, live in disjoint files and meet at interfaces you
   can state exactly before anyone starts; and running them at once saves
   more than briefing the builders, integrating their work and the context
   they lack. When in doubt, do not split. Weigh your own capability and
   your builders' (your contract's Builders section names both): weaker or
   cheaper models lose more to splitting, through requirements that drift
   between parts and errors at integration, so they should split less.
   Keep tightly coupled work, and anything that touches a shared invariant,
   yourself. The request's explicit constraints outrank this step: where it
   forbids sub-agents or limits the process, follow it.

   Build what you keep in this context: the implementation, the research it
   needs and its tests; do each bounded read yourself. Hold every
   requirement of the request across all the parts it touches: a rule
   stated once applies everywhere it bears. If you split, plan first: 2 to
   8 parts, each built by a leaf builder in an isolated workspace that owns
   paths no other part touches; write each interface exactly (signature,
   types, error cases) before the builders start; copy every cross-cutting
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
4. **Verify and review at once.** Delegate the reviewers your contract asks
   for on the committed change with `wait: false`: each a fresh leaf that
   shares your workspace and only reads. Several work alone, on different
   models where the policy allows, and never see each other's findings. While
   they read, run the project's build, lint/format and full test suite once
   (the fast checks where your Checks section says so), and follow your contract's `wait_for` rule. Run it in the foreground or
   wait on it: never end your turn while a check runs. With no reviewer
   asked for, that run is the whole of this step. Hand a reviewer this and
   nothing more:
   - the acceptance criteria, in the few lines that settle what done means;
   - the exact base and head commits (`{{base_commit}}`
     and `git rev-parse HEAD`; for a change stacked on another item's
     branch, the base your contract's Dependencies section defines) and the
     changed paths;
   - the checks you ran, their results and the commit they ran on;
   - the risks you know of;
   - the repository guidance it must apply and only the parts of a spec that
     bear on the change: no conversation, no project history.

   Choose its effort yourself, never below medium even when your own is
   lower, and never below one your contract names: medium for ordinary risk, high where the change's risk is medium or more,
   security or an invariant is at stake, or the brief asks for depth. Require the
   verdict your contract shows, on the head it read, with actionable
   findings (path, issue, impact, remedy), each blocking one with the
   `citation` and the rerunnable `probe` your contract names.
   Tell it to read the whole change, list the behaviour the request requires or clearly implies,
   probe that behaviour and return every finding in one verdict, even after finding a blocker.
   Pass on your contract's bounds for reviewers and its blocking class:
   only blocking findings fail; the rest are follow-ups. Prefer a model other than your own where the policy in your
   contract allows one; otherwise use your own and say so in the summary.
5. **Fix.** Before applying a blocking finding, reread the request or spec
   text it cites. If the finding contradicts it, dispute it as your contract
   says, quoting that text, and change no code for it. Fix the other
   blocking findings and failed checks yourself while context is
   warm, in new commits, and rerun the checks the fix affects. Run the full
   suite again only for a fix whose broad impact you can name, or where the
   project's policy demands it; never because a tree that passed was
   committed. Leave follow-ups open and list them in the `pr.body`.
   A second look is owed after a failed verdict and for any commit after a
   pass: Archon delivers only commits a passing reviewer read, so batch
   fixes. Only the first whole-change read takes as many reviewers as your
   contract asks; each re-review is ONE new agent that reads only the fix
   (`base` the head the earlier reviews read), given the request verbatim for reference.
   Use the contract's fix review order. Send the open IDs and what they require,
   each beside its fix or dispute and the text it cites. Give the first head for paired evidence.
   Verify each mandate with no other requested or documented behaviour changed,
   and classify each new blocker. No new whole-change read is owed once coverage
   holds. A new commit after a pass needs a delta review. Any missing
   whole-change read starts at the merge base.
   Run any review the precheck names as missing. If the
   operator adds scope while a review runs, let it finish, keep its verdict
   for the commit it read, and have the whole change read again with the
   addition. After three failed rounds, follow the contract's cap rule.
   Settle disputed findings with evidence.
6. **Finish or fail.** When checks and review pass on the committed head,
   precheck the record, apply any correction it asks for, and complete the
   task. If the correction limit is reached, hand in the record so Archon
   can check it at settlement. An unresolved blocking finding, a failed check,
   or a required review you could not run fails via `fail_task`. Advice left open fails nothing.
   Reserve `BLOCKED:` for an action only the operator can take and
   `ESCALATE:` for work that needs another pipeline. Leave a clean working
   tree, with every child finished or cancelled.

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
