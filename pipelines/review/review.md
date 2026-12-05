# Review: {{task.title}}

{{task.brief}}

Work in `{{workspace}}`, on `{{branch}}`, for `{{repo.name}}`. Do not touch
the operator's checkout at `{{repo.path}}`. Attempt {{attempt}}.

{{feedback}}

You lead the review of an existing pull request. The section on the pull
request under review names it, the head Archon froze and checked out here, and
where the change starts (`{{base_commit}}`). This item changes nothing: commit
nothing, push nothing, edit no file. Archon refuses the review once the branch
moves off that head.

1. **Size.** Read the repository guidance and the pull request's diff from its
   fork point to the head (`git diff {{base_commit}} HEAD`), then the callers
   of what it changes: enough to brief reviewers, not to review it yourself.
2. **Review.** Choose the initial reviewer's model and effort from the allowed
   models sized to the change's risk and importance, and state one line of why
   (unless `<stage>.review` pins it). Delegate ONE persistent read-only
   reviewer (on `strict`, start the second after the first sends its findings) sharing this workspace, with `wait: false`.
   Hand it:
   - what the pull request claims to do, from its title, description and
     linked issue (`gh pr view <url>`), and the acceptance criteria you read
     from them;
   - the exact base `{{base_commit}}` and head (`git rev-parse HEAD`), and the
     changed paths;
   - the repository guidance it must apply, its tests and how to run them;
   - the risks you see, above all for code from outside the project:
     secrets, network or file access, build scripts, CI workflows, new
     dependencies, and anything that runs at install or build time.

   Require an exhaustive Round 1 (all critiques at once) with concrete
   evidence (`file:line`, command and output, screenshot for UI, brief/doc
   quote), blocking by impact only (nits are non-blocking). Use
   `wait_for(tasks=[<reviewer task>])` for a round message or task exit. Send
   an explicit release message after the verdict, then await the task.
   Reviewer 1 may request ONE additional reviewer (`model`, `focus`,
   `reason`), up to the hard cap of 2 reviewers total; give the second
   reviewer the first's findings.
3. **Verify.** While they read, run the project's build, lint and tests on
   this head once, read-only: build output goes to the cache your contract
   names, never into the tree. A failing check is a blocking finding.
4. **Finish.** Call `complete_task` with the verdict and review record your
   contract requires, naming the agent id of each reviewer it rests on, and no
   ship record. With every reviewer passed and the checks green, the verdict
   is `pass`. With a blocking finding or a failed check it is `fail`: fix
   nothing, list each finding (path, issue, impact, remedy, `blocking`) and
   give the checks' output, so the author can address them. Call `fail_task`
   only when the review could not be done. Leave a clean tree, every child
   finished or cancelled.

Keep the summary to what the orchestrator acts on: the pull request and head
reviewed, the verdict, the checks with their results, and advisory findings
left open.
