# Changelog

## Unreleased

### Added

- A reviewer plan (`<stage>.review`) is checked where it enters the queue.
  `enqueue` and `update_item` refuse a key whose stage does not hold the
  pipeline's review or delegates no reviewers at the item's review level.
  `enqueue`, `update_item` (also one that leaves the plan as it is),
  `steer_item` (also a live note) and dispatch refuse a reviewer whose model
  the policy denies or whose effort is over `max_effort`. The error names the
  key, the reviewer, its model and effort, and the rule, also when the
  reviewer's model or tier does not resolve; before, such a plan was taken
  and the lead learned of it only at delegation.
- A steer or `update_item` that changes a running item's model plan replies
  `ItemSteered` (protocol feature `steer_adoption`) and records, per key the
  whole request changed, whether the running attempt adopts it now or it
  applies from the next attempt. A retune Aether refuses, or of an attempt the
  steer stops, applies from the next attempt, even when a note of the same
  steer is still owed; `<stage>.review` and `<stage>.workers` keys always
  wait, and a kept agent whose reviewers or worker policy changed (also one
  given workers where it had none) is replaced rather than resumed. An update
  of a running item that only re-sizes its stages (new tags, say) says so too,
  and a key the request put back as it was is not listed. A running item's
  update refuses a `<stage>.review` key for a stage a steer removed.
  `archon queue steer`, `queue show` and the MCP tools print it. Clients that
  did not declare the feature get the item reply as before.

### Fixed

- Independent review counts only agents delegated with role `reviewer`.
  Exhausted reviewer replacements block further reviewer dispatches and
  settlement as a pass. Replay keeps valid legacy replacements after
  earlier children and settlement events are pruned. Standalone review
  stages apply the citation and proof rules of their issued contracts at
  submission and settlement.
- Record-only review handoff refuses non-ignored untracked product files
  and honors explicit fail verdicts. An empty dispute commit can reach
  capped confirmation when it carries the finding trailers, and the
  confirmation must explicitly withdraw the disputed findings.

- Immediate and timed clarification fallbacks use a durable, keyed note.
  The daemon retries delivery after a lost receipt, disconnect or restart,
  and keeps the asking stage exempt from the stall watchdog until Aether
  acknowledges the note.

- A drained restart waits for delivery fast checks already in flight. New
  spawn, team merge and delivery claims wait until the drain is released or
  the replacement daemon takes over. A protocol-27 client with the old
  1,800-second default can request the restart and gets the 30-second drain.
- The detached updater refuses `restart --now --keep-aether` if its plan
  restarts Aether. A cancelled or expired drain that leaves archond running
  can be replaced by another pinned update. The updater waits for live
  orchestrator status and refreshes `archon mcp` on the configured Aether
  endpoint when that daemon survives the Archon swap.
- An item queued `onto` a pull request that is merged while it runs now
  ships: its change is merged over the updated base and delivered as a new
  pull request from its own branch, with the usual description, a line
  linking the merged one, and a risk label never lower than that pull
  request's; the item then counts as an ordinary item with that pull
  request. One closed unmerged, retargeted, merged at another head, or whose
  merge conflicts (or changes files a configured fast check has not passed)
  stops with a `BLOCKED:` error. If it closes after the push, the blocker
  identifies the commit already on the branch. A dirty local worktree
  delays adoption without losing the delivery receipt on restart. Before, delivery pushed
  to the merged pull request's branch and failed, so the work had to be
  queued again from the base by hand.
- Enqueue links a new item to an earlier one as a near-duplicate
  (`supersedes`) only when both are for the same repository and pipeline and
  their briefs share at least 80% of their words, besides a near-identical
  title. The enqueue result (MCP `enqueue`, `archon queue add`) now names the
  matched item and why, and says the link is advice only, so a wrong match
  can be ignored. Before, a similar title alone linked an unrelated item, and
  the new one was cancelled as a duplicate.
- A dependency is built on only when it delivered a branch of its own. One
  whose run shipped nothing (a no-change or measurement item) or delivered
  into another pull request (`onto`) is now only waited for: its dependent
  starts from the base, with no pull request looked up. Before, the dependent
  failed at start with a missing pull request (or was refused for an `onto`
  parent), and every item after it was cancelled. A parent with its own
  unmerged pull request, or with `ship = local` a branch it committed, is
  stacked on as before. `queue show` and `get_item` now say of each
  dependency whether the item stacks on its pull request (a passed review's
  included) or waits for it.
- Which dependencies an item stacks on is now recorded with the branch it
  forked, and kept for every later run on that branch, none included: an
  ordinary retry after a fresh one no longer drops the stack, and a retry of
  a parent no longer hides the pull request its child forked from. A queued
  fresh retry shows its new branch as undecided, and an item that checks no
  branch out (`ask`, a scratch errand) only waits for a passed review. The
  review a branch carries is recorded at its fork, so an item stacked on one
  that only waited for a stack on a review is no longer held to that review.
  A dependency is classified by how its own run delivered, not how the
  repository ships now, and a delivery the item can no longer carry refuses
  its start with what to do.
- A branch a run started on before this release has no record of its fork,
  and Archon no longer infers one. An ordinary retry on it, and a refresh or
  restack fix of it, is refused when the item has a stack row or a
  dependency in its repository, and its delivery when a `review` item is
  among what it may build on, a refresh or restack fix among them counting
  for the item whose branch it worked on; each says to run `archon queue
  retry <item> --fresh`, whose new branch forks from the dependencies as
  they are now and records it. A stack row kept from before this release
  names no delivery, so restacking no longer merges, settles or retargets
  by whichever pull request GitHub lists for the parent's branch, nor
  merges the item over the landing of a parent such a row already shows
  merged: it raises the same blocker once and leaves the item as delivered,
  and `archon queue refresh` of the item is refused the same way before
  anything is merged in place. `queue show` and
  `get_item` mark such a dependency `unrecorded`. An item with no
  dependency in its repository is retried on its branch as before.
- A refresh or restack fix works only on the branch its item's next start
  takes. One that finished before its item was retried `--fresh` is refused
  when retried, also when the fresh retry was cancelled before it started:
  the stack Archon records goes with the new branch, not the one the fix
  worked on. The refusal says to retry the item, and to refresh it once it
  has delivered. A changed `worktrees.branch_prefix` leaves branches the
  same way.
- A stacked pull request's base is changed only while the run that opened
  it is still its item's last: the item is held against a new start from
  the check until the edit is done.
- A start never adopts or deletes a branch of the item's name that no run
  started on: it is refused, saying to delete the branch or retry `--fresh`.
  A new branch is made at the commit Archon read for its base, given to git
  as that commit, so a base that moves meanwhile cannot leave the branch
  elsewhere than recorded.
  A start that gives up removes only the branch it created, and only while
  it still names the commit the start made it at or its own merges moved it
  to: a branch another writer committed to in between is kept.
- With `ship = local`, an item queued after a dependency whose pull request
  merged starts only when the commit it checks out holds that merge (as a
  commit, squash or rebase; the head is fetched from `origin` when missing).
  Otherwise the start is refused and says to update the base.

### Changed

- Every reviewer a stage delegates (direct, adaptive, swarm integrate; whole
  reads and re-reviews) runs at `medium` effort or higher, even when its lead
  runs at `low` or the item's plan names a `low` reviewer; an explicit higher
  review effort still wins (with effort sizing, a named or configured effort
  above `medium` is that reviewer's least, which the rubric only raises), and
  only a model policy capping efforts at `low` lowers it. The effort rubric no longer offers `low` for reviews. Existing
  `model_plan` files load unchanged: a planned `low` reviewer is raised.
- Reviewers are told to list the behaviour the request requires or clearly
  implies (ordering and precedence, boundaries, invariants of rejected
  operations, interface shapes, formats) and to probe the change for each
  themselves. A new blocking finding quotes the request in `citation` and gives
  `probe` (`{"command", "expected", "observed"}`, all filled), a probe the lead
  can rerun that shows the violation. The gate records a new blocker lacking
  either as a non-blocking follow-up before any other check, never as a
  refused record, so a `fail` whose blockers all lack one passes with them as
  follow-ups. Only an earlier finding recorded blocking that a re-review upholds
  needs no new probe: the first finding to list its ID upholds it and keeps the
  probe recorded for it, and another finding under that ID is a new one. A lead
  issued its contract before this change keeps the rule it was issued, and its
  reviewers, and the replacement of one that returned no verdict, are told that
  rule. A recorded finding's description carries its probe, so every handoff can
  rerun it: a re-review that words the blocker anew or replaces its probe rewords
  the record, which a resumed lead is handed too.
- `adaptive` is one build pipeline whose lead decides whether to build alone
  or split. Its description is now "One lead that builds alone or splits large
  independent work, has it reviewed, and Archon ships it". It no longer sets
  `alone = true` and declares `[pipeline.workers]` again (balanced tier, medium
  effort, at most 4 at once); an item's `build.workers` plan key replaces that
  instead of being ignored. The lead builds it itself by default, multi-file
  and multi-module changes included, and splits only a large change whose
  parts are independent, live in disjoint files and meet at interfaces it can
  state before starting, when running them at once saves more than briefing,
  integrating and the context builders lack. It weighs its own capability and
  its builders': weaker or cheaper models split less. When it splits it makes 2
  to 8 parts, each with the paths it alone owns and the interface contract,
  copies every cross-cutting requirement into each affected part and sequences
  dependent parts after their prerequisites. Every builder gets the item's
  request verbatim from Archon. The orchestrator routes `direct` for one
  author and `adaptive` for one lead that decides whether to split.
- The contract of a lead that may start workers states the lead's own model
  and tier beside the worker models allowed, and offers (the lead's choice,
  never required) to let builders talk: the lead puts the Team coordination
  rules into each builder's instructions and sends each a roster message with
  Aether's `send_message`. The lead's `complete_task` structured data carries a
  `builders` record, `{"started", "roster", "peer_messages"}`, and its summary
  says the same in one line. Its fields ask for what happened in the same
  words whether talk was offered or not; a lead whose plan permits no builder is
  still told its own model and tier and records none started.
- Approved-intent acceptance counts as builders every model a delegating
  lead's worker policy permitted its builders (kept per stage run, a whole tier
  standing for its catalog models), so no delegated builder's model judges or is
  recorded as independent.
- A pipeline with `alone = true` never reads its `<stage>.workers` plan keys at
  enqueue, steer, dispatch, effort-reason or quota checks: a denied or retired
  model there, or an exhausted worker tier, no longer refuses or holds the item.
- New global config key `[limits] peer_messaging` (default `true`, Archon's
  global `config.toml` only): a measurement switch. With `false` the lead's
  contract omits the peer-messaging offer and roster guidance, so talk on and
  off can be compared without a separate pipeline.

- A reviewer's `resolved_findings` entry confirms a finding by structure only:
  the ID string, or an object with that `id` and an optional `status`
  (`"resolved"` or absent confirms, `"open"` does not, any other value is
  refused by `submit_verdict`). Notes beside the `id` are never read, and an ID
  that any entry leaves open, or that a review lists again in `findings`, stays
  open. Before, a delta reviewer's confirmations given as objects were dropped,
  so a lead could not finish after a fix every reviewer had confirmed. The gate's
  refusal now says why no review confirmed each open ID
  ([#546](https://github.com/mengsig/archon/pull/546)).
- A blocking review finding must cite the request (a verbatim quote, or a spec
  or doc line with its path) in `citation`, or give `evidence` (a test name,
  command output or code line) for a defect that needs no spec. A reviewer
  result with a blocker that has neither is refused as malformed. Leads reread
  the cited text before fixing and may dispute a finding the request refutes in
  a commit carrying its `Review-Fix` trailer and the refuting quote; the next
  reviewer upholds it with a citation or withdraws it with
  `"status": "withdrawn"`. Delta reviewers get the request verbatim and check
  that no other requested or documented behaviour changed
  ([#547](https://github.com/mengsig/archon/pull/547)).
- Every child delegated beneath a running stage is sent the item's brief
  verbatim as an Archon note, cut at 16 KiB with a pointer to
  `archon queue show <item>`, with the documents it names. A child with role
  `reviewer` is told to check each stated requirement. A child that already
  holds the whole brief gets no second copy. The work-stage contract puts the
  request's explicit constraints above the default process: a request that
  forbids sub-agents means building alone with the required reviewers still
  delegated, and an empty `<stage>.workers` plan key sets the item's worker cap
  to 0 ([#549](https://github.com/mengsig/archon/pull/549)).

### Fixed

- A lead's create frozen with its item's request as `child_preamble` no longer
  stalls once Aether lacks the feature: the lead an earlier try left is
  recovered with its preamble, a create that never left Archon goes out
  without it under the same key, and one that may still land holds the stage,
  shown by `get_stage`, instead of a second create beside it. A child is
  trusted to carry its lead's preamble only while Archon holds the connection,
  to an Aether with the feature, that the lead's create went out and was
  answered on; any child seen after a reconnect or restart, or under a lead
  recovered later or created by an earlier build's create, is sent the
  request as a note. A held or recovered lean create keeps its lean host
  context when that Aether lacks lean too, and stays held while it does,
  even once `child_preamble` is back. The create sent without its preamble is
  replayed alike: once it may have left Archon it never goes out again with
  another host context, but its lead is recovered or the stage held.
- Archon sends a child the item's request only once the delegation policy
  admits it, and its brief stays pending until settled, so neither the event
  that announced it nor a sibling whose brief keeps failing loses it. A pending
  entry an earlier build queued before the check waits for it, a refused
  child's is dropped, one a note already reached is settled silently, and one
  with no record of a passed check is dropped unsent and shown by `get_stage`. A child's adoption is recorded in one transaction, so an
  interrupted one is checked again, and its brief is owed in the same write
  that records the policy admitted it. Early children are briefed outside the run
  table's lock.
- A child's note is frozen at its first attempt, before its request file is
  first written, and every retry, or attempt racing it, repeats it under the
  key earlier builds used, even after its lead is resumed warm under a new
  stage run, so a child never gets the request twice or an older version
  last; each retry writes the file the note points at again. A note an
  earlier build froze as plain text is sent only once its request file, opened
  without following links, is a regular file of the request's exact length.
- A cut request's pointer names a file keyed by the request's content, never
  the item as later amended, and stays one line when the workspace path holds
  a newline; a path too long for a preamble leaves the lead without one
  rather than stopping the stage. A refused note or an unwritable request file
  is recorded beneath its stage, shown by `get_stage`, and as owed before
  the lead is told. Each dispatch pass delivers a warning still owed to the
  lead or, once the lead refuses it, to the operator, so none is lost when
  archond stops partway; the operator is told each new text a warning holds,
  and each text owed stays owed until it is delivered itself.
- Stage hang and stall detection uses fleet progress, including descendants'
  tool events, and checks again before cancelling a stalled lead. Aether
  lease renewals no longer reset the idle timer. Zero stall minutes disables
  the watchdog independently of the hang guard. Only nonblank assistant text
  refreshes an open call through transcript messages, and a repeat hung call
  must still be overdue when rechecked before cancellation.
- Legacy stage deadlines migrate in place. A lead woken past an obsolete
  timeout keeps its model and effort, and resuming without an item deadline
  renews and records the seven-day park. Deadline reserve calculations handle
  large minute windows without overflowing. The same sweep can retry a
  pending helper deadline cap and extend a held lead's deadline. A legacy
  migration stays pending if a live helper refuses its deadline raise.
- Review coverage checks inferred fixes through the delivered head and honors
  explicit open IDs. Settlement replays the saved review scope and verdict
  across restarts and upgrades. Same-branch retry prompts include the IDs the
  delivery gate held open, including confirmations from deltas that skipped
  their fixes. Carried reviews respect persisted objections even when Aether
  prunes the reviewer. Delivery pins a trailer-based approval to the reviewed
  commit, including on rerouted deliveries. A later edit and restore cannot
  reuse that approval.
- A stage result that says `"unfinished": true` never passes a gate or ships.
  Before, a whole ship record that said it was unfinished still shipped, and an
  unfinished reviewer pass still counted toward a majority. Such a result now
  takes the record repair turn, which tells the next agent to finish what is
  left, and a second one fails the run.
- A lead that ended early and cannot be resumed, because it is gone or because
  the catalog now refuses its model, has its whole tree stopped before the
  record repair starts, the lead too when it delegated nothing. The repair
  waits until Aether shows that lead ended, not only until its cancel is
  accepted. Before,
  reviewers it delegated kept running beside the fresh lead, and a resume onto
  a refused model was not handled. If its result said `"unfinished": true`, the
  repair is told to finish the work.
- A reviewer's blocking fail read before a lead's early end still stands after
  the warm resume. Before, the resumed lead could ship on its other reviewers'
  passes by leaving that reviewer out of its record.
- A cold repair lead can submit reviews from earlier leads. Archon checks the
  full history for blockers and requires a distinct list of up to 12 reviewers
  that includes a passing reader of the final head. When the list is missing
  or invalid, the refusal offers names the lead can submit. If one choice
  needs too many names, Archon checks alternative readers before asking for
  more review. The record, its correction, and any requested review refer
  to the same commit even if the worktree moves during verification.
  Archon orders earlier stage runs by attempt, start time, and creation order
  so it can carry reviewers from attempts with matching timestamps.
- A long-lived lead that ends a turn with its task open and nothing it
  delegated still running is reminded once, then stopped with a reason. Before,
  it stayed parked until the stall watchdog or its deadline caught it. Archon
  acts only while Aether still shows the lead waiting on its inbox alone,
  reminds a lead that parked before its spawn was recorded, and retries a stop
  whose cancel failed. The park event and that later check never both remind a
  lead, so the reminder is sent once and the next park is always seen. A lead
  that a message made ready while Archon checked is not stopped. A check still
  owed when archond restarts, whose settlement Aether did not answer, or made
  while another settlement of the stage was in flight, is made again.
- A `review` item whose required pull request comment the engine's approval
  refused no longer fails and loses its passing verdict. Its lead hands
  Archon the verdict and the prepared comment, which names the reviewed head,
  before posting; Archon keeps them verbatim with the frozen head and refuses
  a report it cannot keep. A refused post completes with `"publication":
  {"state": "refused", "reason": …}`, the item succeeds, and its completion
  notice is a "Review passed, post refused" blocker, written with the run,
  naming the reason and how to authorize the post; the orchestrator hears
  it too, as the item's summary leads with it, and `get_stage` shows the
  kept comment. A final report of the post that cannot be read raises a
  "post refused or unconfirmed" blocker instead of passing as a routine
  success. `archon queue retry` on an unchanged pull request head posts the
  kept comment without a new review: its lead is asked for the post alone,
  with no review to run and no one to delegate, and is credited, from
  Archon's own records of the kept pass rather than from Aether, with that
  pass's verified reviewers in any order. The delivery is refused once the
  pull request's base no longer starts its change where those reviewers read
  from; a `--fresh` retry then reviews again, unless the pull request was
  retargeted, which only a new `review` item can review, or GitHub shows
  no base its head shares history with, which nothing can review until it
  does. Items stacked on the review keep its pass meanwhile and ship
  nothing once a retry lost it, however that retry ended and up to the
  push itself, which looks at the pass last, with its credentials read and
  its `git push` ready to start; a review that succeeded stands for them
  only on a pass its own run verified and did not go back on in a later
  attempt of its review stage,
  and a retry of one that holds none is taken. A `--fresh`
  retry, which drops the pass as it
  queues, is refused while they depend on it; on a moved head the retry is
  refused, so a new `review` item reviews the new head. A retry whose kept
  review a finishing run changed after the retry weighed it is refused
  with nothing queued, and a fresh one before it tears anything down. A
  run that fails keeps no pass its own reviewers made, nor one it or a
  lead it replaced reviewed again, and neither does a run that succeeds
  past its skipped review stage; a worker the lead delegates is not
  counted as a reviewer, nor its own failing check as a review. A lead
  replaced in the run that kept the pass reviews again. `publication` is a
  review post only in a pipeline that declares a review and delivers
  nothing, and only from the stage holding that review, never from a
  reviewer it delegated. Archon never posts the comment itself.

### Removed

- The built-in `swarm` pipeline. Its files moved to
  `docs/examples/pipelines/swarm` as an example user pipeline that keeps the
  team-stage machinery (`kind = "team"`, `roles_from`,
  `.archon/swarm-plan.json`, roster messages) available. Enqueueing `swarm`
  without a user or repository pipeline of that name is refused with a message
  pointing at `adaptive` and the example; an item queued on it before the
  upgrade fails at start with that reason and blocks nothing else.

### Fixed

- Update handover fixes from the review of
  [#541](https://github.com/mengsig/archon/pull/541):
  - An archond that accepts the updater's connection but misses its 5-second
    handshake is up, not stopped. The update stops at that step, resumably,
    with nothing planned. Before, it was recorded as down: the updater skipped
    its restart and could report done while the old archond kept serving.
  - A second `archon update --yes` follows a running update only once that
    updater records its job, only for the same installation, and with
    `--version` only when the job installs that release. Otherwise it stops
    and names the running release. It succeeds only when the job it followed
    ends done on the release it asked for. Before, concurrent `--version A`
    and `--version B` callers could both exit 0 after only A was installed.
    It follows only the job the running updater published under a lock held
    until that updater exits, never a record a finished, failed or
    interrupted updater left, and says it is waiting until then. An older
    release's updater publishes no job, so after 30 seconds the command says
    to follow that update with `archon status`. The updater leaves the job,
    as it ended, in the file it published, so a command that resumes after a
    later update replaced the record still reports the job it followed. When
    the updater it followed was killed before it reported, the command says
    so and names the resume, even when a later update finished that job. A
    `--version` command waits for an unpinned update to choose its release
    before it compares them, and a job recorded with an error never counts
    as done.
  - `--version` is matched against the release an update installs, not the
    one it selected. An unpinned update whose latest release is older than
    the installed one keeps the installed release, so `--version` of that
    latest release no longer resumes it and exits 0 without the downgrade.
    A command whose own updater ends succeeds only when that updater's job
    is done on the release it asked for. That updater reports its job in a
    receipt of the command's own, so a command that resumes after another
    update replaced the record still reports its own job, also with
    `--json`, and no longer fails because the record moved on. The updater
    writes the receipt only while it is the very file the command made,
    known by its inode, never through a link or into another file or a FIFO
    put in its place; the command reads it from the file it holds open.
    When the updater cannot record its failure, it still reports it, with
    both causes.
  - Before each step after the release is installed, the updater checks
    again, under the install lock, that the installed archon is the release
    the update installed; before a step stops or starts a daemon, also that
    the installed Aether serves it. When another install replaced archon in
    between, for example `archon update --no-restart`, the step stops and
    starts nothing, the update is not recorded as done, and the message
    names the command that reinstalls the release. Aether's protocols are
    checked even when its version did not change: a record an older updater
    wrote never checked them. An Aether that changed before the handover was
    planned is taken when it still serves the release.
  - A pinned downgrade keeps a copy of the updater under
    `update-worker/<version>/` in the data directory before it installs the
    older release, which may not read the update record. A failure then says
    to resume with that copy (`<copy> update --yes`), and `archon status`
    names it too. The copy only finishes the update it was kept for, never
    another release, and is removed when that update is done. Before, a
    retry with the older `archon` could select the latest release. The copy
    knows itself by its own location and the `kept-for` marker beside it:
    run for another instance's data directory, it refuses before it opens a
    job, and an installation in a directory of the same shape, which has no
    marker, still updates itself. Only copies marked for the data directory
    are removed, never such an installation, anything else under
    `update-worker/`, or another instance's copies behind a linked
    `update-worker`. A downgrade keeps its copy only in a directory it made
    or marked, and stops before it installs when that place holds anything
    else, an installation included. The directory takes its name with its
    marker already in it, so a downgrade interrupted while it made the
    directory can be run again instead of being refused; anything else at
    `update-worker/claim`, where it prepares that directory, is left as it is
    and named. A command that followed an updater that was killed takes the
    resume it names from that job's own record only: the kept copy once a
    downgrade recorded it, and then never a plain `archon update --yes`. When
    another update has replaced the job, it names that update. A job that
    finished in the meantime needs no resume. When the record is gone or
    unreadable it says so. For an unreadable record, it directs you to the
    kept updater's JSON status to confirm the job ID and unfinished phase
    before resuming.
  - `archon daemon upgrade --archon` runs `archon update --no-restart` for an
    installer's binary, so with `[update] auto_update` it no longer starts a
    handover of its own beside archond's restart.
  - A failed `aether update` is kept in the update record and no longer stops
    the handover when the installed Aether serves the release: its minimum
    version and its protocol range. The release's supported Aether protocol
    range, not only its minimum version, is checked before either daemon
    stops. When that check fails after a failed `aether update`, both
    errors are kept.
  - A configured remote `trusted_origins` with capitals (say
    `https://Box.ts.net`) no longer leaves every retry stopped at
    'Reapplying the remote configuration': the configuration is normalized
    before it is compared with what archond serves.

## 1.7.0

Released 2026-12-02.

Archon 1.7.0 bounds stage agents by an item's deadline, hands over Archon,
archond and its aetherd in one resumable `archon update`, closes settled
questions by themselves and makes review rounds converge. It requires
**Aether 1.5.1**. Update Aether first with `aether update --version v1.5.1`
and restart aetherd, then run `archon update --yes`. The protocol is now 27.
There is no store migration.

Measured on hard set v3: blocks passed out of the blocks run. The Aether
candidate is the 1.5.1 candidate; Archon is this release on it.

| Model | Blocks run | Native | Aether 1.5.0 | Aether candidate | Archon |
| --- | --- | --- | --- | --- | --- |
| Haiku | 220 | 90 | 105 | 98 | 111 |
| Luna (stopped at 129 of 220) | 129 | 47 | 55 | 56 | 56 |

On Luna, Archon is not worse than native; its comparisons with both Aether
arms are inconclusive.

### Added

- `withdraw_question` (MCP, the orchestrator only) closes a question it asked
  with `ask_operator` that no longer needs an answer, with its reason. It
  cannot close a confirmation, a gate or another agent's question. It is part
  of protocol 27; a shared-mode Aether registration needs
  `withdraw_question = "mutation"` in its `classes` ([#530](https://github.com/mengsig/archon/pull/530)).
- An item may carry a `deadline`, its caller's wall limit for the whole item:
  `enqueue` and `update_item` take it (RFC 3339), and `archon queue add` has
  `--deadline` and `--timeout <age>`, resolved once at enqueue. Each stage
  agent's deadline is the earlier of its stage's window and the item's
  deadline, so the agent and every child it delegates to stop by it, the
  contract names it and says when it binds, and the deadline warning fires
  against it. No wake, hold, steer extension or delayed retry moves a stage
  past it, and a stage that would start after it fails `item deadline passed`
  instead. Before, an agent planned for its full stage window and the caller
  cut it off mid-work. The protocol is now 27 ([#518](https://github.com/mengsig/archon/pull/518)).

### Changed

- A stage lead that may delegate is created with its item's request as Aether's
  `child_preamble` when Aether advertises it, so every child it delegates starts
  with the request in its instructions. The text matches the note children got
  before, cut to stay within Aether's 16 KiB limit. Those children no longer get
  the request as a note; a reviewer is sent only its order to check each
  requirement. An Aether without the feature keeps the note.
- Update handover follow-ups. The updater no longer mistakes a status probe
  for another updater when it takes its lock. It retries an orchestrator
  replacement refused while archond's Aether link is down, for up to two
  minutes, before it stops resumably at that step. An earlier archond on the
  same protocol gets the `--wait` grace period instead of an immediate stop.
  A failed update no longer blocks every launch: it resumes only when the
  operator answers, and `archon update --yes --version <release>` switches a
  pending update to another release until archond is stopped. `archon daemon
  restart --now` and `--cancel` negotiate the new `restart_control` feature,
  so an earlier protocol-27 archond gets a clear answer. Restart replies say
  when Archon's aetherd keeps running, MCP refresh hints name the command for
  the Aether in use, and aetherd's stderr (`aetherd-stderr.log`) and the
  updater's output (`update.log`) are kept in the data directory ([#542](https://github.com/mengsig/archon/pull/542)).
- An accepted `archon update` runs as one detached, resumable job. It
  verifies the release, updates Aether, hands over archond and Archon's
  aetherd, briefs a new orchestrator generation and reapplies remote access.
  Follow the steps in the terminal, `archon status` or the feed. Run
  `archon update --yes` to resume after a failure, or set
  `[update] auto_update = true` to accept updates automatically ([#541](https://github.com/mengsig/archon/pull/541)).
- A refused ship or review record names the field and what a valid value
  looks like, such as ``Expected: `"review": {"verdict": "pass",
  "reviewers": ["agt_…"]}` ``. A record that `submit_verdict` finds malformed
  can be corrected twice at the same branch head; a third such refusal there
  is final, and the stage fails with it. A new commit starts over and still
  needs its review, and a correction never turns a refused record's `fail`
  into a pass or a `no_change` claim, or its pass into a skip. The cap does not
  change how a reply with no `structured` or a failure is settled. Before, a refusal often gave no valid
  shape and nothing bounded the attempts. The stage contract states the
  cap ([#523](https://github.com/mengsig/archon/pull/523)).
- The stage contract tells agents to defer the full test suite only when an
  integration gate will test the final tree. Without one it says to run the
  configured full checks (within any operator or repository limit) and report
  any check not run as an unresolved gap, never as passed. Before, any
  repository with checks was told the suite runs after integration ([#521](https://github.com/mengsig/archon/pull/521)).
- The stage contract's deadline section reserves the window's last fifth (at
  least 10 minutes, never over half) for final verification, review and
  hand-off, and says time running out never makes unverified work pass. The
  deadline warning now comes as that reserve begins, so a short stage is
  warned 10 minutes before its end instead of a fifth ([#518](https://github.com/mengsig/archon/pull/518)).
- No message from archond reaches a stage agent labelled an authenticated
  operator instruction any more. The hung-call wake, deadline warning, quota
  report and release, roster, resume and record request, inspection clear,
  clarification assumption, refusal echo, initiative contract and
  orchestrator steers go as Archon's own note. Only the operator's words keep
  the label: an operator's steer note, now headed "Archon relays the
  operator's steer", chat to the orchestrator, and a design note's words and
  the operator's answers in its thread, now headed "Archon relays the
  operator's words", with its pictures. The note's context (app details,
  chain, references, instructions, and on a resume the agent's and Archon's
  thread entries) goes just before them as Archon's note. A steer's
  model notice goes as Archon's note apart from the note beside it, and the
  notes steered in while a kept agent was parked follow its resume note each
  under its own key, as its author's; a refused model is reported as such,
  never as a steer that did not arrive. Design
  notices Archon writes itself (preview unreachable, finish, undo) go as its
  note too, and a delivery an earlier archond already sent as a message
  under the same key counts as sent after the upgrade. A design delivery or
  steer an earlier archond left owed records no author, so it goes as
  Archon's note headed "(queued before upgrade; provenance unknown)", without
  its pictures, even when the operator wrote it: Archon never grants operator
  authority without a recorded provenance. One the earlier archond had sent
  already counts as sent, and a resumed fix settles on its answer to the
  unmarked message its inbox holds ([#516](https://github.com/mengsig/archon/pull/516)).
- Benchmark trials tell Archon their real wall limit as the item's
  deadline, two minutes before the harness kills the trial, and record
  whether it was passed ([#519](https://github.com/mengsig/archon/pull/519)).

### Fixed

- A lead that ends its task without its stage result, or with one that says
  the work is unfinished, is resumed once in the same agent before any cold
  retry. Its worktree, history and reviewers stand, and no retry is spent. A
  second early end gets the record repair with a fresh agent, as before. A
  passing review that an earlier attempt of the run left on record now counts
  while the branch still holds its head. A lead that ships that head unchanged
  needs no new review, and one that commits past it owes only a delta review
  of the new commits. Before, the next attempt started cold and reviewed the
  whole change again.
- A clarification's fallback now reaches its lead when nobody answers. A lead
  kept for a later attempt of its slot never got the timeout's fallback, since
  delivery looked for the attempt that asked, and one fallback Archon could not
  deliver held back every later one. Delivery now finds the asking agent's
  live attempt and retries each fallback on its own ([#544](https://github.com/mengsig/archon/pull/544)).
- A stage question that no orchestrator can answer (none created, not running,
  or blocked on a spent quota) records its fallback at once, with why, and the
  reply says to proceed; it no longer waits the whole clarification timeout.
  With a running orchestrator the question waits as before ([#544](https://github.com/mengsig/archon/pull/544)).
- Every failed or cancelled stage records why: a blank error or a cancel
  without a reason records a line saying nobody gave one, `archon queue show`
  prints a cancelled stage's reason, and a failed stage's headline quotes the
  first line of its first stopped slot's cause ([#544](https://github.com/mengsig/archon/pull/544)).
- `archon queue wait` no longer exits 1 while its items still run when archond
  is slow to answer. `get_item` of an item with an approved intent read its
  acceptance under archond's writer lock, so it queued behind busy stage
  writers and could pass the 60s request timeout; it now reads on a reader
  connection. `queue wait` also retries a poll archond did not answer (1s,
  doubling to 16s, at most 8 in a row, noted on stderr) and reconnects a
  dropped connection or feed, failing only when archond is gone or the limit
  is reached ([#543](https://github.com/mengsig/archon/pull/543)).
- Archon waits for its own aetherd to answer while the process is alive,
  reports migration and backup progress when Aether provides it, and
  reports a failed child with its startup diagnostics ([#540](https://github.com/mengsig/archon/pull/540)).
- Restarts wait only for archond's spawns, merges and deliveries, for 30
  seconds by default. Aether recovers stage agents on restart.
  `archon daemon restart --cancel` and `--now` steer a pending restart.
  A drain timeout releases dispatch and posts the exact restart command ([#540](https://github.com/mengsig/archon/pull/540)).
- Status, doctor and update distinguish a stale running aetherd from an
  outdated Aether binary and point at the daemon that needs restarting ([#540](https://github.com/mengsig/archon/pull/540)).
- On Linux, `daemon stop`, `daemon restart` and `archon update` can hand over
  an archond on another protocol. Archon verifies the socket peer owns the
  data lock and sends it SIGTERM through a pidfd. Relaunch waits for the
  outgoing daemon to release its log lock as well as its data lock ([#539](https://github.com/mengsig/archon/pull/539)).
- Detached archond and Archon's own aetherd start without the caller's Aether
  job or agent tags. On Linux, they also leave the caller's Aether systemd
  scope so Aether can reap the agent without stopping either daemon ([#539](https://github.com/mengsig/archon/pull/539)).
- `archon remote setup` restarts archond when it needs to load the mount
  settings, then checks the address and offers pairing in the same run ([#539](https://github.com/mengsig/archon/pull/539)).
- The open question list only holds questions that still need the operator. A
  settings confirmation whose change is already in force, or that can no longer
  be applied (you are told), a merge confirmation whose pull request was
  merged, closed or moved on, and a question from an ended agent or about an
  item cancelled since now close by themselves with the reason, including the
  ones already stale at upgrade. Closing applies nothing. Before, they stayed
  listed for good, and some could not even be rejected: `/reject <n>` now
  declines a confirmation, and `no` closes one whose earlier answer was refused
  or whose execution left the question open. Authority checks use the apply
  paths' own validation, so disabled learning closes unapplicable corrections
  and undos while a memory retry with feedback still to deliver stays open ([#530](https://github.com/mengsig/archon/pull/530)).
- Work queued `onto` a pull request could judge the wrong diff: its base was
  read from the registered checkout's `main` and `origin/main`, which nothing
  fetched, so a stale checkout widened a one-line pull request to every commit
  since. Each start now fetches the pull request's base branch from `origin`
  (updating only `origin/<base>`) and starts the change where the head left
  it. A base that cannot be fetched fails the item with the reason ([#528](https://github.com/mengsig/archon/pull/528)).
- The remote web app can load all its assets concurrently behind
  `tailscale serve`. Archon now defaults to 128 HTTP connections and 16
  upgraded WebSocket sessions. An explicit `[remote] max_connections` still
  caps both unless `max_http_connections` overrides the HTTP cap ([#527](https://github.com/mengsig/archon/pull/527)).
- A review could reach its cap and tell the lead nothing: the third failed
  reviewer was missed by the event that should have counted it, so the lead
  got only the ordinary list of the round before, waited, and failed. The
  sweep now counts every running stage's review (once a minute, each pass once
  the lead waits), so a lead at the cap gets the instructions or its stage
  stops with `ESCALATE:`, and a failed review only the sweep reads still sends
  the lead its finding IDs. A stop saved but never issued is now issued, and a
  stage at the cap, or possibly at it, whose review cannot be counted or
  handed over for 30 minutes ends with the error. While `Review-Fix` trailers
  are missing the lead is told which IDs still lack one and after which head,
  and told again whenever that changes ([#524](https://github.com/mengsig/archon/pull/524)).
- A re-review whose structured result settles every open blocker is read as
  a pass even when its prose names them (`Verdict: PASS. The blocker was
  fixed.`), not refused as a disputed pass. It settles them when its
  `verdict` is `pass`, it lists no finding but `"blocking": false` ones, and
  its `resolved_findings` names every blocking finding ID open before it on
  the gate's own list or handed on by an earlier attempt of the same run;
  unknown IDs count for nothing. A review carried from an earlier run is read
  the same way, in order. Only the words `blocker`,
  `blockers` and `blocking` stop disputing it: every other check of the prose
  reads as before (`(risk high)`, `No open issues were investigated`, a
  `FAIL` line). With no open blocker, or a record or branch that cannot be
  read, the prose is read as before ([#512](https://github.com/mengsig/archon/pull/512)).
- Strict review no longer runs a stage out of time with successive fix
  rounds. A re-review reads a missing or weak test it finds anew
  (`"category": "test-gap"`) as a follow-up, and a re-review fail with no
  other blocker passes; defects and open earlier IDs still block. At the
  review-round cap, archond ends the stage itself after 30 minutes with no
  new commit, nothing the lead delegated running and a fix trailer or the
  confirmation still missing, rather than leave the lead waiting, and tells
  the lead which `Review-Fix` trailers it still owes. The 30 minutes start
  again at each new commit and when the confirmation instructions arrive;
  instructions Aether acknowledges no send of within 30 minutes end the
  stage too. The findings note's
  open blockers are now the gate's own, so a retry keeps a carried blocker's
  one ID and only a pass that holds for the head resolves one ([#513](https://github.com/mengsig/archon/pull/513)).
- A passing final round no longer fails finished work at the gate for
  `required whole-change review coverage still outstanding` or for a commit
  after the last pass. When every fail on record is answered and one more
  review of the final head would settle the record, the stage gets its repair
  turn with the exact step: delegate one reviewer of the whole diff from the
  merge base, name it beside the reviewers named before and resubmit;
  `submit_verdict` says the same. A fail of that review stands like any
  other, and a second such refusal is final. Before, the run failed and the
  item was requeued. A finding with no `blocking` field and an advisory
  severity (`minor`, `low`, `nit`, …) no longer counts as a blocker, opens a
  review round or refuses a reviewer's pass, and the contract says a later round's new blocker names a
  concrete failure and the confirming review reads the whole change from the
  merge base when no reviewer named did. Strict coverage counts are
  unchanged ([#536](https://github.com/mengsig/archon/pull/536)).
- A Claude login that fails no longer fails work. A stage task that Aether
  fails with `provider_auth` (or "Failed to authenticate" from an older
  Aether), and a stage agent or orchestrator that Aether suspends on its
  login, pause new stages on that engine while other engines go on. The
  stage waits without spending a retry, and the operator gets one alert per
  outage, with a reminder every 2 h. Archon probes the login at least every
  5 minutes (before: up to 30), resumes the waiting stages once it works and
  posts how long the outage lasted. A stage's login waits no longer run out
  (before: 48 per slot). Alerts, logs, status and retry notes name only a
  fixed cause, never the engine's error text. `archon status` and `queue_status` show the pause ([#517](https://github.com/mengsig/archon/pull/517), [#522](https://github.com/mengsig/archon/pull/522)).
- A backlog split into sibling items that edit the same files now delivers
  whole. The orchestrator chains such items with `depends_on` or keeps them as
  one item; a merge refused because a sibling landed first (a conflicting pull
  request, or a local base that moved) names `refresh_item` instead of a retry
  that reran the stale branch; and a pull request whose reviewed refresh
  resolved the conflict merges at the refreshed head, as a local branch already
  did, instead of being refused as "moved since it was reviewed" ([#510](https://github.com/mengsig/archon/pull/510)).
- Live design keeps a picture only once it shows the state the operator's
  note describes. The agent reads each picture and reports it right or
  wrong; a blank, missing-element or unlike-final picture is not kept, and
  the note says why there is none, so later stages no longer take a plain
  page or an error screen as proof ([#529](https://github.com/mengsig/archon/pull/529)).
- Garbage collection never reclaims a retryable worktree: a failed item
  keeps its build caches and every other ignored file for its retry, and
  only `gc_after` removes its worktree. Cache cleanup deletes only the
  known build-output directories, never anything under `.archon/` ([#514](https://github.com/mengsig/archon/pull/514)).
- A stage whose committed change and review already pass is no longer
  failed over its record. A refused reviewer list gets the exact correction
  when completed review evidence already passes the head, a stopped lead's
  cause is kept, and one record repair turn opens only after the change and
  its review are verified again. A redundant pass no longer unsettles a
  settled confirmation, while a new blocker still fails ([#545](https://github.com/mengsig/archon/pull/545)).

## 1.6.7

Released 2026-11-28.

Archon 1.6.7 adds Google models through the Antigravity CLI, as an opt-in
provider, and lets a live design session start any repository's preview
stack and remember how. It requires **Aether 1.4.4**, the release with the
Antigravity (`agy`) engine. Update Aether first with
`aether update --version v1.4.4` and restart aetherd, then run
`archon update --yes`. There is no store migration.

### Added

- Design sessions start the preview stack of any repository. The design
  agent tries the repository's saved preview recipe first, then its
  documented preview or dev route, then infers the stack, and starts the
  backends and databases the page calls. Each process is recorded so it is
  stopped with the session, and each Compose stack runs under a project of
  its own, `archon-<item>`. Before the preview is shown, `design_preview`
  checks that the page and every step's readiness URL or port answer, and
  names what does not. The agent sets a script's own project and state knobs
  (such as `DEV_PREVIEW_PROJECT`, `DEV_PREVIEW_HOME`) to the run's, never
  deletes state it did not create, and asks the operator about a failed
  dependency install instead of working around it (#509).
- The session remembers how: the working stack is saved per repository as a
  recipe (commands, order, ports, readiness checks and env var names, never
  values) for the next session. A port that differs per run is saved as how
  to pick it (`port_pick`: `"free"` or `{"env": "NAME"}`), never one run's
  number. The new `design_recipe` tool reads it; `archon settings --repo
  NAME` shows it and `--clear-design-recipe` forgets it. New requests:
  `design_recipe` and `clear_design_recipe` (#509).
- Google models through the Antigravity CLI: the `antigravity` provider and
  `antigravity/gemini-4-hydrogen`, `gemini-4-neon`, `gemini-4-carbon`,
  `gemini-4-argon` and `gemini-3.8-flash`. The provider is opt-in: Archon
  picks its models only when a `model_plan` or `[models] allow` names them,
  never by default, as a fallback or by learned routing, and an unnamed
  `provider_weights` entry weighs at most 1. Archon places them in tiers,
  which Aether leaves unset: Flash is `fast`, Carbon and Argon `balanced`,
  Neon and Hydrogen `strong`. The model's original provider stays preferred:
  a secondary route such as `antigravity/claude-opus-5-5` serves Archon's own
  picks only while the vendor's own provider lists no model. It needs Aether
  1.4.4 and a signed-in `agy`. See
  [Antigravity](docs/configuration.md#antigravity-google-models) (#508).

### Changed

- The required Aether release is 1.4.4 (`archon doctor`, `archon update` and
  the installer) (#508).
- Review rounds again follow the 1.6.4 rule for delta reviews: a delta
  reviewer fails only on a defect in the commits it reads or an open finding
  left unfixed, and a new finding in code a passing review already read is
  non-blocking. A fail no longer follows from any blocker anywhere, so a fix
  round no longer reopens code that already passed. Finding IDs,
  `Review-Fix` trailers, `resolved_findings`, carried-forward omissions and
  the final confirmation after three rounds are unchanged.

### Fixed

- Tearing down a design session's Compose stack removes only what belongs to
  the run. It takes the item's own project `archon-<item>` down with plain
  `docker compose down --remove-orphans` from the files it started from; when
  Compose cannot read those files (a repo script's variables unset), the
  project's containers are removed with their anonymous volumes. Then, also
  when its containers were already gone, only the networks and volumes
  labelled `com.docker.compose.project=archon-<item>` are removed. Compose's
  `down --volumes` is never used, as it removes a declared volume by its
  configured name whoever's it is: every other project and external volume
  keeps its volumes (#509).
- Stage leads no longer stall or loop in review, the cause of the 1.6.5 and
  1.6.6 bench timeouts where Archon trailed plain Aether. The findings note
  now lists only open blocking findings and is not sent when none is open, so
  follow-ups no longer read as an order to fix them and review again. It is
  sent once Aether lists the reviewer completed, so it carries that review's
  own blockers rather than the previous list. A blocker in it counts as
  resolved as the gate counts it, by commit ancestry, whatever order parallel
  reviewers came in. Review notes reach the lead as Archon's own trigger, no
  longer labelled an authenticated operator instruction. The note about an
  unreadable reviewer result no longer interrupts the lead, which left Codex
  leads parked on their inbox. The contract says a lead's Aether parent, a run
  node, never replies, so leads ask with `question` (#511).

## 1.6.6

Released 2026-11-26.

Archon 1.6.6 fixes and completes the live design preview, turns live
design sessions on by default, and still requires **Aether 1.4.3**. Store
schema 32 adds how each design picture was taken; pictures taken before it
keep only their viewport. From 1.6.5, `archon update --yes` is enough; from
an earlier release, update Aether first with `aether update --version v1.4.3`
and restart aetherd.

### Added

- The live design preview hands what a headless browser cannot show to the
  operator's device. A file chooser opens the device's own picker with the
  input's `accept` and `multiple`, and files can be dropped on the page.
  Files go to a private directory of the session's browser profile under safe
  names, and are deleted when the preview stops or restarts. The limits are
  64 MiB a file, 32 files at a time and 256 MiB a session. Downloads, up to
  64 MiB each, are offered to save. Native dropdowns and date, time, month,
  week and colour inputs open a sheet. Links and `window.open` meant for a
  new tab open in the preview, with **Back** to return. Text the app copies
  can be copied out with one press, and pasting types into the app. Only paired operator devices may
  send or fetch files; observers are refused. New requests:
  `design_file_part`, `design_file_set`, `design_file_drop`,
  `design_download`, `design_picker_answer` and `design_go_back` (#505).

### Changed

- Live design sessions are enabled by default. Only items with `proposal = live`
  start a design stage; set `[design] enabled = false` to turn sessions off
  (#503).

### Fixed

- A design screen open while the agent starts the app switches to the live
  preview on its own when the dev server accepts connections late, as Vite
  does while it compiles its first page: archond waits up to three seconds
  for the accept before refusing the preview's connection, and a preview that
  still does not start is told on the screen instead of waiting on
  "Starting" until a reload.

- JavaScript dialogs in the design preview show the page's message and a
  prompt's suggested answer, and still wait for the operator's answer. A page
  opening a new tab or window no longer ends the preview. On a Mac, Cmd+A, C,
  X, V, Z and Shift+Z now run their editing command in the app (#505).
- Scrolling in the live design preview works like a browser tab. A scrolled
  page's frame showed the top of the document instead: Chromium's screenshot
  clip is in page coordinates and Archon gave it the visible area's, so a
  sticky header was drawn a third of the way down under an empty band. Frames
  and crops are now taken where the page is scrolled to, a phone page wider
  than the screen is shown zoomed out as Chromium shows it, element boxes and
  crops on that zoomed-out page match the frame instead of its top-left
  corner, and comment-mode picks on a scrolled page find the element under the
  pointer, right-to-left pages scrolled sideways included. PageUp, PageDown, Space, the arrows, Home and End now scroll the app, wheel line and
  page steps and trackpad fractions are converted to the app's pixels, and
  frames come ten a second while you scroll (#504).
- Fast scrolling no longer floods archond with input or shows a red "at most
  16 requests may be in flight" error. Input goes one request at a time, and
  archond ends each within about 20 seconds, so it runs in order; meanwhile
  wheel ticks at a point in one direction add up and pointer moves keep the
  latest, and input archond turns away while busy is sent again a few times.
  The web app holds any request but input past archond's in-flight limit
  until a reply comes, and a request that never gets a reply frees its place
  after 30 seconds. A preview that falls behind shows one quiet status line
  instead of toasts (#504).
- A key, mouse button or finger can no longer stay stuck down in the design
  preview. archond alone tracks what is held (a press once sent, a release
  once Chromium answers it); after any input request that fails, times out or
  is turned away, or once a page's stream ends with input still queued (and
  again after any input it had already sent runs), it lets go of everything
  held before the next request, or within about three seconds if none comes,
  each release with its own deadline (#504).
- Swiping on the phone preview scrolls the app instead of raising red
  "Must send a TouchStart first" errors. Chromium lifts the finger on a zoom
  reset, and a lost input request let go of it too, so every later move of
  that swipe was refused and counted as lost input, which cancelled the next
  swipe as well. archond now drops a move or end for a finger no longer down,
  treats an end Chromium already made as done, cancels a finger still held
  before a new touch starts, and sends ends and cancels without points as
  Chromium requires.
- The sticky header no longer jumps down or vanishes in preview frames while
  a page scrolls, on desktop and phone. A clipped screenshot made Chromium
  redraw the page at the clip while the scroll ran on; stream frames are now
  Chromium's own picture of the view, at a lower quality when a view is too
  detailed for the frame budget, never clipped.
- A file of a type the page's file input does not accept is refused, picked
  or dropped, with "That file type is not one the app accepts here (.txt,
  .csv)." The prompt stays open for another pick, as it does for a file that
  is too big or for a second file where the input takes one. A drop is
  held to the input it goes to: the one dropped on, a label's, or the one
  file input in the drop zone holding it. `accept` extensions, compound ones
  such as `.tar.gz` included, match without regard to case; MIME types and
  `image/*` style wildcards match the type the operator's browser gives the
  file, which `design_file_part` now carries as `media_type`. An `accept` is
  matched whole, past the 200 characters other page text is cut to; one over
  4 KiB is refused rather than cut, and the chooser says why.
- Answering a confirm, prompt or alert in the preview takes effect at once.
  The answer waited behind the click that opened the dialog, which waits for
  the answer, so it settled only at the 8-second input deadline. A dialog
  the app opens right after another is shown too, and a dialog still open
  when the operator's browser comes back or reconnects is shown again, once,
  instead of leaving the preview frozen. Switching the preview's
  size while a dialog is open says to answer it first and keeps the size it
  has, instead of a red "Browser call timed out:
  Emulation.setTouchEmulationEnabled" after 15 seconds with the preview half
  resized.
- The web app sends one preview size change per session at a time: a newer
  choice waits for the answer and replaces any older one still waiting. A
  refused change goes back to the size archond last confirmed and ends the
  switching state, and a view asked for before a change was answered no
  longer undoes it. Quick clicks on Desktop, Tablet and Phone end on the last
  one: the size buttons no longer move under the pointer (the "Switching to…"
  label kept no room and a chosen size's bold text widened its button), and a
  resize no longer overlaps a stream frame's screenshot, after which Chromium
  kept drawing the old size and every frame was withheld. A size archond
  confirmed that the frames still do not show after 8 seconds is asked for
  once more and then given up with a message, so "Switching…" always ends.
  The preview no longer shifts about 12 px after a click or scroll: it was
  fitted to the desk with its padding, so the desk could scroll.
- Phone previews follow Chromium's mobile layout: a page wider than the phone
  zooms out, and its fixed bars move with the visual viewport as on a device.
- When the app opens a new tab, the preview's status line says the preview
  followed it and that **Back** returns, until the operator goes back or
  reloads. The design subscription has a new `new_tab {message}` event.
- A live design whose layout did not change no longer fails intent
  acceptance with a "layout gap". The ledger recorded only the CSS viewport
  of a picture shot at clip scale 2, so a 1440×900 reference was a 2880×1800
  image; the build took its picture at 720×450 and scale 2 to make 1440×900
  pixels, the narrower page reflowed, and the judge failed it. Each ledger
  picture now records how the browser took it: viewport, the page's device
  scale factor, its mobile and touch emulation, area, the screenshot's clip
  scale and pixel size, never the overlay. The build is told to replay
  exactly that and copy it into its result; acceptance refuses a result declaring another
  capture, or a built picture of another pixel size, before judging, and a
  judge reports a pair still taken differently as a capture mismatch. Store
  schema 32 adds the capture to design pictures; pictures taken before it
  keep only their viewport (#502).
- `archon doctor`, `archon status`, `archon update` and the installer report
  an installed Aether older than the required release (1.4.3) as unsupported,
  instead of accepting it because its protocol is compatible (#501).

## 1.6.5

Released 2026-11-25.

Archon 1.6.5 adds live design sessions and requires **Aether 1.4.3**.
The installer selects `v1.4.3` for a fresh installation. To upgrade an
existing pair, update Aether first with `aether update --version v1.4.3`
and restart aetherd. A confirmed update run by Archon 1.6.5 selects that
version when the installed Aether is older.

### Added

- Live design sessions (#497). `proposal = live` (also `archon queue add --proposal
  live`, the New item switch and chat) inserts a first `design` stage in place
  of `propose`. The agent runs the app's dev server and archond shows it in a
  sandboxed headless Chromium streamed as pictures to the web app, where you
  point at elements, comment, compare before and after, undo, and approve a
  ledger Archon builds from its own records. Off by default. Needs `[design] enabled = true`
  and Chrome or Chromium (`archon doctor` checks). Protocol 25 adds the design
  requests, events and the `design_sessions` feature. See
  [the security notes](docs/design-sessions.md#security) for preview isolation,
  operator access and what notes share with agents.
- Design follow-ups, references and an iteration tree. Any note can be
  followed up with a new note that continues it; a note can reference up to
  5 earlier ones; the Tree tab shows each chain with its versions, older
  versions can be viewed as pictures, and **Continue from this version**
  undoes the newer versions with new revert commits. Finish shows one card
  per chain with its history. The agent gets the MCP read tool
  `design_history`. Protocol 26 adds the `design_iterations` feature; store
  schema 29 adds the design tables and 30 adds `follows` and `refs` to design
  notes. Schema 31 preserves per-capture targets, commits and sketches when
  multiple pictures share the same bytes. Back up the store before upgrading
  if you need to return to an older release. A store from a build of this work's own branch, which recorded them
  as 25 and 26, upgrades in place and keeps its design records.

- Queue and PR timing reports separate dispatch, execution, retries and review
  (#491). Model evidence includes quality signals alongside cost and timing
  (#487). The daemon reports learned stage overruns (#486).
- The queue links near-duplicate work (#488), advises on routing and records
  routing misses (#490). Reviews track findings and confirm committed fixes
  at the round cap (#489).

### Changed

- Archon deduplicates learned advice and retires underperforming lessons
  (#485). SQLite, Rust dependencies and CI actions were updated (#461, #493).
- The full benchmark compares the previous two releases with the integration
  branch on Haiku and Luna (#460).

- The mobile app shows the embedded release version and matches command
  results by submission ID, including after a feed replay.

- Stage leads take fewer turns on a small, passing change. The stage
  contract now says a lead delegates no more whole-change reviewers than its
  review level names, not even one to confirm a pass: a further reviewer is
  only a read the review rules require (a delta read of a fix after a
  blocking fail, a whole-change read after an amend or rebase, or the
  replacement of one that counts for nothing). Leads paste the reviewer
  verdict JSON verbatim, and the reviewer adds its `risk` call to that JSON.
- Items whose pull request is for an integration branch (such as `next`)
  run fast checks, not the full suite. Their stage contract now says so even
  where the repository names no check: format, lint and the tests of the
  crates or packages the change touches, through the CI slot script; the
  full suite only for a release pull request, release preparation or a brief
  that asks; and reviewers read that evidence rather than rerun the full
  suite. Release and stacked changes keep the default checks.
- `scripts/ci-slot.sh` keeps CI light on a shared machine, as Aether's
  `scripts/ci_slot.sh` does: in its slot it waits for `CI_MIN_FREE_GIB` of
  free memory (default 6, for at most `CI_MEM_WAIT_MAX_MIN`, default 30),
  runs the command in a low-priority systemd user scope (`CPUWeight=20`,
  `IOWeight=20`, `MemoryHigh=$CI_MEMORY_HIGH`, default `6G`) under `nice`
  and `ionice`, and caps test threads at `CI_TEST_THREADS` (default 4).
- A stage whose contract asks for no verdict, such as `direct`'s
  `implement`, no longer records `verdict_note = missing_verdict_line` when
  it settles under its run's driver.

### Fixed

- Stage views attribute spend, including late delegate costs, to the originating
  attempt (#484, #496). Swarm retries rerun only the selected slots (#483).
- The daemon repairs movable model selections refused at agent creation (#482)
  and recovers quota-held reviewers on eligible models (#481).
- Gate failures include their causes (#478). The daemon checks review and ship
  records within the stage (#480), keeps reviews across chained stack landings
  (#463) and stops retrying PR validation errors (#479).
- The orchestrator recovers after a tool error (#462). Proposal intent
  references stay within Aether's limits (#464).
- The CI slot bounds its systemd probe and validates memory limits (#495).
  Job sizing honours `CI_SLOT_MEMINFO`, and stage instructions render
  integration branch names containing backticks correctly (#498).


- Approved-intent acceptance honours the model the orchestrator or operator
  pinned for `intent-acceptance` (when policy permits it and it can see the
  images) and skips a judge whose provider is out of quota, so a spent
  provider no longer fails the item. A retry after a usage-limit failure
  moves to the next eligible judge. A pin that shares a builder's model or
  vendor is labelled `acceptance: not independent`, and refused under
  `[review] independent_acceptance = true`.

- The review page at a live design session's approval gate is now a
  decision page: a summary with the answers on top, one card per note with
  its before and after pictures side by side, the commit and files changed
  and its status, and the full brief folded at the end. A note whose after
  picture was captured always shows it and binds it to the approved intent,
  and a picture is called withheld only when you switched it off: a card that
  had no picture when the review opened no longer counts as switched off.
- The bench's archon arm no longer voids a trial when the orchestrator
  delegates a helper: Aether lists the helper's events (its creation, task
  and turns) among the orchestrator's, and the harness now skips every event
  of an agent the orchestrator created. Any other agent's event still stops
  the trial. Stage turns and time on the smoke tasks are back within 10% of
  v1.6.3 (`bench/results-trim-1.6.5`).

## 1.6.4

Released 2026-11-20.

Archon 1.6.4 requires **Aether 1.4.2**. The installer selects Aether
`v1.4.2` when no Aether is installed and keeps an existing one. A confirmed
`archon update` run by 1.6.4 selects `v1.4.2` for an older installation.
The update from 1.6.3 runs 1.6.3's own Aether step, so upgrade Aether first
with `aether update --version v1.4.2` and restart aetherd. Features
that need nothing new from Aether still work with Aether 1.4.1, as their
entries say.

### Added

- Every item records where each field of its model plan came from, beside
  the plan as `model_origins`: for each stage entry, separately for the model
  and the effort, the source (`explicit`, `learned`, `tier`, `fallback`,
  `sizer` for the effort sizer, `migrated` for a model the catalog no
  longer serves that archond replaced, and `escalation`, which nothing sets
  yet), who
  chose it (operator, orchestrator or daemon) and when; a
  tiered entry also records who asked for its tier.
  Enqueue, initiative members, update, retry, steers, pipeline switches,
  refreshes, restack fixes, dispatch tier resolution, provider reroutes and
  the distillation errand all record it. A steer that names the value already
  stored still records it as explicit. `get_item` shows each entry's origin.
  `archon status` counts, over unfinished items, the fields no writer
  accounted for (`unattributed`, which should be zero) and the fields stored
  before origins were recorded (`legacy_unknown`).
- The daemon moves a model or effort again only when it filled that field
  itself, including a `migrated` one. A field a caller named, a legacy one
  and an unattributed one are pins for dispatch, reroutes, quota holds and
  recovery.
  A pinned tier is still resolved to a model when dispatch starts a run, and
  moves only within that tier afterwards.

- Repository watches ([#442](https://github.com/mengsig/archon/pull/442)):
  the orchestrator's `watch_repo` tool has the GitHub sync watch a registered
  repository's open pull requests, with one conditional `GET` per page of 100
  per interval (at least 5 minutes) and no model cost while nothing changes.
  Each walk of the list is compared with the stored snapshot (head,
  `updated_at`, requested reviewers, comment and review counts), and a new
  pull request, head or review request (a user or a team), or a new comment
  or review, raises one `github_watch` trigger, which is news with no
  operator standing; a label or edit alone does not. A watch is eventually
  consistent: a walk the request budget cuts short stores nothing and resumes
  five minutes later, and a pull request a page shift hides is told by the
  next walk, so news can be an interval late but is not lost
  (`docs/vnext/ARCHITECTURE.md` §f lists the accepted limits). A trigger
  tells 20 changes in full and names every other by kind and number; a
  change names every difference of its pull request (`also`). Watch news is
  kept through news compaction and folded into one event per repository
  while it is held, which names at most 10,000 pull request numbers and
  reviewers and says `truncated` past that. A restarted archond asks no
  watch in its first five minutes, and `repo_watches` marks a watch
  `truncated` when its list fills the 1,000 newest open pull requests a walk
  reads. Only a registered repository with a github.com `origin` can be
  watched, so a watch inherits the registration's trust and reads nothing
  the sync of linked issues could not; `watch_repo` never registers one.
  GitHub requests cannot set or remove a watch; removing the repository
  drops it, whoever removes it. The orchestrator prompt now forbids polling
  GitHub from a schedule.
- The orchestrator prompt and the `direct` pipeline's notes and nudge now
  send work that names concurrency, locking, security or a migration to
  `adaptive` ([#440](https://github.com/mengsig/archon/pull/440)). This is
  guidance: nothing re-routes an enqueue by its words. An `implement`
  ESCALATE for such risk carries a "re-queue on adaptive" hint.
- `queue show` prints that a reviewer is exempt from a stage's worker policy
  ([#440](https://github.com/mengsig/archon/pull/440)).
- Review verdicts are recorded
  ([#448](https://github.com/mengsig/archon/pull/448)). A `review`
  pipeline's FAIL completes the lead with `VERDICT: FAIL` and structured
  findings, and the run and item fail with those findings listed first. It
  never merges. `archon model-evidence` scores review-only leads.
  - Findings carry `"blocking": true|false`: a pass beside a non-blocking
    high finding stays a pass, and an unmarked finding keeps the severity
    rule.
  - A stage run keeps `verdict_note` (`disputed_pass`,
    `missing_verdict_line`, `hedged_verdict`). `archon model-evidence`
    reports `disputed=` apart from the pass share. Old Unknown verdicts are
    read again from their stored results. No migration.
- A disputed pass gets one restatement turn before completion
  ([#450](https://github.com/mengsig/archon/pull/450)). A stage that holds
  its run's verdict can submit it through the new `submit_verdict` tool
  while it still runs. A verdict Archon cannot read as pass or fail is asked
  back once; the restatement is final, and a restated FAIL fails the stage
  whatever it finishes with. The one ask is kept by stage attempt across
  archond restarts and stage-run replacements. e2e-testing, e2e-strict and
  release-journey re-run `setup` only for a FAIL with a finding whose
  `fault` is `environment` (`on_fail.when = "environment_finding"`), so a
  disputed pass costs one extra turn, and re-runs setup only when its
  restatement is such a FAIL. It needs no
  Aether change and works with Aether 1.4.1.
- A deterministic effort sizer for unpinned efforts
  ([#451](https://github.com/mengsig/archon/pull/451),
  [#452](https://github.com/mengsig/archon/pull/452)). At enqueue each item
  gets a risk class (mechanical, ordinary, elevated, critical) from its
  title, brief, tags, review level and diff size.
  - Effort is the orchestrator's choice: the sizer never changes an effort a
    plan sets and never raises one unless `[models] sizer_max_effort` is
    set; it only lowers default-effort stages of mechanical items. With
    `sizer_max_effort` set (global config only), it may raise default-effort
    stages of elevated and critical items up to that effort. The policy's
    `max_effort` caps everything. `x_high` is planned only on Claude Code
    and Codex.
  - The sizer never changes an effort a learned route supplies; that effort
    is still held to the policy and engine caps. Each attempt records
    `risk_class`, `effort_source` and `effort_reasons`.
  - The decision is frozen in the stored plan. A retry keeps it. A revise or
    reshape clips carried values to the current caps with a reason. A steer
    re-sizes only stages not yet started.
  - A woken sized agent is held to its stored plan and the policy cap, and
    retuned to match. A pin over the policy cap is still refused.
  - `[models] effort_sizing = false` restores 1.6.3 behaviour. New fields
    are optional, and it works with Aether 1.4.1.
- The orchestrator's notice that an item failed or was cancelled now adds a
  failure class and a suggested next step
  ([#453](https://github.com/mengsig/archon/pull/453)). Initiative members
  send no such notice. Archon never raises effort or changes models on its
  own after a failure.
- Archon shows each provider's quota pace and warns once when a window is
  projected to run out before it resets
  ([#454](https://github.com/mengsig/archon/pull/454)).

### Changed

- A completed stage whose delivery record is broken gets one repair turn
  before the run fails. A record is broken when the result has no
  `structured`, or names no reviewer although a review is owed. The stage is
  entered again with the refusal quoted, and a kept agent is resumed in
  place. Reviewers are still checked against the agents the lead delegated
  itself, so a repair cannot name one that never reviewed.
  - One turn, marked. Each stage run now carries a persisted `record_repair`
    marker, `open` or `spent`. The repair attempt and every later attempt of
    its stage are `spent`: a broken record of one fails the run, with no fix
    loop, and its kept agent is not asked for the record again. So does a
    `spent` attempt whose `structured` still holds no valid ship record.
  - A stated failure always wins in a stage that owes a delivery record (a
    review or the ship record). A fail verdict in `structured` or in the
    summary's last `VERDICT:` line, or a summary that opens with `ESCALATE:`
    or `BLOCKED:`, fails the stage with the reply as its agent sent it,
    whatever the stage's gate and even beside a valid record. It gets no
    repair turn and no record request, and nothing of it ships. When a
    resumed agent writes more after its record block, its whole reply is its
    summary, so a failure stated there counts and an indented or fenced
    example does not. A stage that owes no record is judged as before.
  - Such a reply, and one with no `structured` at all, is recorded as sent
    before archond checks anything else in it: the gate passes neither, and
    the repaired reply is verified in full. Only the cap on review rounds is
    still applied first. A reply with `structured` is verified as before,
    whatever its record lacks.
  - A record refused on its merits, such as one with too few reviewers, gets
    no repair turn. A broken one is repaired before the stage's gate and
    scenario checks read it.
  - A stage run whose outcome was recorded before this release carries no
    marker and replays as it was decided then: gate, scenarios, then the
    record, with no repair turn. A stage run still going at the upgrade is
    marked when its outcome is recorded, and gets its repair turn.
  - A run that fails on a second broken record is a failed run like any
    other: with `[review] auto_repair` on, the item's one automatic retry
    may still follow it.
- The stage contract states that Aether refuses a delegation with more than
  16 `references`.
- An initiative member's plan is checked as an enqueue's is: an effort above
  its stage's default needs a reason, given in the member's new
  `model_reasons`.
- **The orchestrator costs less to keep.** A stage's `info` message no
  longer wakes it: it rides with the next wake, or wakes it by itself after
  30 minutes plus the coalescing window (`trigger_coalesce_ms`), while relay,
  escalation and question still wake it as before (`[orchestrator]
  quiet_info`, default true). A backlog too large for one trigger goes out
  in several, in order. The orchestrator compacts at `[orchestrator]
  compaction_tokens` (default 160,000, at most 200,000) when the
  connected Aether announces the `compaction_tokens` feature (Aether 1.4.2);
  Aether 1.4.1 keeps the model's threshold and is sent nothing new. The
  threshold applies to generations created from then on. Idle for
  `idle_compact_after_minutes` (default 50) with more than half that in
  context, it is compacted once before its prompt cache expires. After an
  upgrade that changes its prompt or tools, a fresh generation replaces it
  at its next quiet idle moment, retried every ten minutes while it fails
  and announced in the feed after three failures
  (`[orchestrator] refresh_on_upgrade`, default true). Until then `archon
  status` shows `upgrade refresh delayed` with the reason in place of
  `prompt outdated`, also while no successor could be started. News held
  for the orchestrator is kept, not dropped, while Aether refuses to create
  it. The prompt now has long
  multi-step work, such as report pages and statistics, queued as items.
  Nothing migrates. The rollback is the switches: `quiet_info = false`,
  `compaction_tokens = 0`, `idle_compact_after_minutes = 0` and
  `refresh_on_upgrade = false`; a threshold already sent stays with that
  generation until `archon orchestrator restart`. An older binary is not
  supported on a store a newer release migrated.

- Effort sizing by the rubric is now the default (`[models]
  effort_sizing`, on unless set false;
  [#449](https://github.com/mengsig/archon/pull/449)). The orchestrator
  prompt says when to use low. The direct, adaptive and code-audit nudges
  are served in the rubric's wording by archond and `archon pipelines list`.
  Reviewer efforts are defaults a lead may lower for a small low-risk diff.
  `[review] default_effort = "low"` is honoured. A stage the plan leaves out
  takes its own effort. The MCP effort enum says `max` needs `[models]
  max_effort`. Each spawn records the effort rule and reviewers it was
  issued. The watchdog, recovery and replay read that record: a resumed
  lead keeps the effort rule and reviewers its agent was issued, while the
  current model policy (`max_effort`, allow and deny lists) still applies.
  A 1.6.3 spawn is read from its own rule lines (permissive when they tell
  nothing). Rollback: set `effort_sizing = false` and restart; new spawns
  then get 1.6.3's effort rules, byte for byte, and in-flight spawns keep
  their rule. Other contract text, such as the `submit_verdict` and review
  coverage rules, stays as 1.6.4 writes it.
- A failed run's failure class now comes from its stage records, not from
  words in its error ([#446](https://github.com/mengsig/archon/pull/446)):
  `timeout` when the stage that ended the run timed out, `infrastructure`
  when Aether reported an infrastructure failure, `budget` when the item's
  budget guard, archond's spawn budget preflight or Aether's cost cap
  stopped it, and `review` when a review-holding stage did not pass. A
  recorded stage kind always wins over the stage id. Only the prefixes
  Archon writes itself are still read (`BLOCKED:`, `ESCALATE:`, the budget
  guards' blockers, Aether's exact cost-stop grammar, the spawns the daemon
  gave up on). A stage whose spawn archond refused because it cannot enforce
  that stage's dollar budget (`stage <id> refused at spawn: model policy:
  cannot enforce the dollar budget for …`) is `budget`, as in 1.6.3: no
  model ran, so it is no loss. Store migration V24 recomputes stored rows
  whose runs are kept and logs old and new counts per class. Pruned runs,
  unreadable runs and runs missing stage rows keep their old class, marked
  `legacy_163`. The old class stays in `failure_class_163` for one release.
- When `create_agent` keeps failing on a full disk or a transport or
  internal Aether error, the stage is marked an infrastructure failure
  ([#446](https://github.com/mengsig/archon/pull/446)).
- The pipeline lines of `archon model-evidence` count only runs that
  finished in the report's range
  ([#446](https://github.com/mengsig/archon/pull/446)). BLOCKED and
  ESCALATED are counted in `blocked=` and `escalated=`, not as losses.
  Review pipelines add `prs_passed=<passed>/<reviewed>` and
  `median_rounds_to_pass`, counted only from a recorded reviewer verdict.
  `archon lessons stats` shows the same columns.
- Pipeline validation reserves the stage ids archond fails runs under for
  its own stops (`budget`, `ship`, `recovery`), so a run's failure class can
  no longer mistake a user stage for the daemon's stop
  ([#447](https://github.com/mengsig/archon/pull/447)). `archon doctor`
  lists any user pipeline that no longer loads.
- Every way a model enters Archon is checked against one fresh Aether model
  catalog ([#443](https://github.com/mengsig/archon/pull/443)): aliases
  resolve to canonical ids, and unlisted or retired ids are refused, naming
  the nearest ids or the successor. Dispatch fails closed: with no ready
  catalog an item waits as `model_catalog_unavailable`, and a retired pin
  blocks with a re-plan hint. A daemon-chosen model moves to a listed
  successor, or else to a permitted tier pick, learned choice or fallback,
  and the item stays held when none is eligible. A superseded model is replaced by its same-provider successor
  in Archon's own tier picks wherever that successor can serve the request;
  pins and fallbacks keep the model named. A kept agent resumed or woken
  after a quota move keeps the model it ran, and fresh stages and cold
  retries follow quota routing; a daemon pick the catalog supersedes, with
  no eligible successor, still runs. Model catalog checks also cover legacy
  plans, the watchdog and a catalog outage, and a superseded model still
  counts for learned routing and errand pricing
  ([#456](https://github.com/mengsig/archon/pull/456)).
- A retry that is not `fresh`, after a stage reached its review-round
  limit, continues on its branch
  ([#455](https://github.com/mengsig/archon/pull/455)). Earlier runs'
  reviews still count while the branch holds their commits. The new commits then need a delta review, plus any
  whole-change reads the review level still lacks. A delta review fails only
  on its own commits or an earlier finding left unfixed. Nothing carries
  when the reviewed head was rewritten or an earlier recorded fail can no
  longer be read. The cap's error lists the choices: continue, accept or
  stop.

### Fixed

- A child delegated after a stage's deadline was extended gets the extended
  deadline, and so does a nested child. Before, a child created from the
  lead's row before the move landed kept the old deadline and stopped early,
  as did any agent it delegated in turn. The raise is one compare-and-raise
  under the stage's steering lock, so it never lowers an extension made at
  the same time.
- A reviewer that Aether blocks as exhausted on a quota or usage limit is
  cancelled after 3 minutes, and its lead is told to delegate the review on
  another allowed provider or to fail the task so the orchestrator re-plans.
  Before, it waited until the stage deadline, and a held stage's deadline
  kept moving. The check runs on its own 30-second timer, apart from
  dispatch. Every 30 seconds it starts a check of each running stage and
  waits for none, so a slow stage delays no other; a stage whose last check
  still runs is passed over. A check waits at most 10 seconds for each
  request to Aether, and the cancel comes within 5 minutes of the block
  first being seen. A wait recorded ahead of the clock, as after the
  clock is set back, counts from now and is saved so. A quota restored within the 3 minutes stops nothing: the
  block is read again, with one `get_agent`, right before the cancel. The
  cancel carries the hint as its reason, and the lead is messaged after it.
  Known limitation: a reviewer whose quota returns in the one Aether round
  trip before the cancel is still cancelled, as Aether has no conditional
  cancel.
- Cost reports attribute recorded delegates to the stage they worked for and
  use each delegate's model and effort. The CLI and MCP report lead and
  delegated spend separately, and can group by effort. Archon now records
  delegation links for the orchestrator's helpers too.

- A review item's frozen head cannot be moved by an amendment, retry or
  steer ([#440](https://github.com/mengsig/archon/pull/440)). A review that
  names another head than the one checked out fails the stage and says to
  queue a new review item at that head.

### Upgrading

Items stored by 1.6.3 or earlier have no origins. Each of their fields reads
as `legacy_unknown` and is treated as a pin; nothing is backfilled. Stored
origins that cannot be read make every field of that item `unattributed`.
Store migrations are one-way: back up `archon.db` before `archon update`.
Downgrading the binary is not supported once a store migration of the release
has run, because an older schema refuses a newer store. See
[docs/upgrading.md](docs/upgrading.md#plan-origins).

Store migration V24 is one-way
([#446](https://github.com/mengsig/archon/pull/446)). Once it has run, an
older archond refuses the store ("store schema version 24 is newer than
this archon supports"). Stop archond and back up `archon.db` (with any
`archon.db-wal`) before `archon update`; going back means restoring that
copy. See [docs/upgrading.md](docs/upgrading.md#store-migration-v24).

A user pipeline with a stage named `budget`, `recovery` or `ship` (other
than a `kind = "ship"` agent) no longer loads, and its name is unavailable
([#447](https://github.com/mengsig/archon/pull/447)); `archon doctor` names
it. Rename the stage, for example to `budget-stage`.

## 1.6.3

Released 2026-11-18.

Archon 1.6.3 requires **Aether 1.4.1**. The installer and a confirmed
`archon update` select Aether `v1.4.1` for an older installation.

### Changed

- `codex/astra` and `codex/sol` now mean GPT-6.2 Astra (`codex/gpt-6.2-astra`)
  and GPT-6.2 Sol (`codex/gpt-6.2-sol`), as Aether 1.4.1 resolves them. The
  documentation's example models name the 6.2 ids.

### Fixed

- A distillation errand is planned only on a model Aether lists. It took the
  cheapest model an earlier stage ran on, so a stage on an id Aether did not
  list, such as `codex/gpt-6.1-astra`, could plan the errand on it.

## 1.6.2

Released 2026-11-18.

Archon 1.6.2 requires **Aether 1.4.0**; the Aether pin is unchanged.

### Changed

- Refurbished the remote web app with a graphite light/dark workspace, a persistent
  phone navigation bar and desktop rail, clearer queue cards, stronger type hierarchy,
  purposeful motion and a new overview with decisions, activity and daily spend.
- Added dependency, stack and initiative graphs, pipeline work graphs with attempts,
  fan-out slots and gates, and agent trees with model, effort, lifecycle and cost.
  Graphs support keyboard, touch pan/zoom and reduced motion without dependencies.
- Added operator commands from Chat, stage-output inspection and merge history.
  Existing pairing, observer permissions, confirmations and strict CSP remain intact.
- Added a bounded read-only `item_agent_states` request for actual delegated-agent
  lifecycle and direct ledger spend; unavailable backend reads fail explicitly.
- Protocol 24 stays 24: a client names `onto_edges` in its `hello` to be sent
  `onto` graph edges, so a 1.6.1 client (such as a running `archon mcp`) never
  meets an edge kind it cannot decode. Unknown edge kinds read as `other`, which
  the schema admits too. The change stream and `changes_page` are unchanged from
  1.6.1 for every client. `task_graph` takes an `ids` filter, which the web app
  uses to read a merged graph's edges.

### Fixed

- The web app shows an observer device no control that changes Archon on any
  screen; the listener still refuses a forced change. Overview and the item page
  read the pause state every 5 seconds while shown, so a CLI pause or resume shows
  without a reload, and agent trees and new items refresh from the change stream.
- Scheduled retries in the web app (boot, busy host, reconnect, stream and
  conversation recovery) wait a capped, jittered backoff, and never less than
  a busy host's `Retry-After`, so tabs that failed together do not return together.
- Graph edge labels that share endpoints no longer overlap, the selected-item panel
  no longer prints "null", and the item Work graph fits on desktop when it opens.
  Settings is marked as the current section, and a refused or dropped connection
  shows a "Can't connect" state that retries with a bounded backoff.
- A tab now settles to its WebSocket alone: idle HTTP connections give their slot
  back after 3 seconds, and a connection beyond `max_connections` gets a `503` with
  `Retry-After` that the app shows as "Can't connect" while it retries. `task_graph`
  draws an `onto` edge from a pull request's owner to items queued onto it. The Inbox
  send button is visible in both themes, labels are at least 12 px, the New item
  submit stays in view, phone chips wrap, metric values align, chat posts sit left,
  a shown tab refreshes at once, and the graph panel lists the item's dependencies.

## 1.6.1

Released 2026-11-17.

Archon 1.6.1 requires **Aether 1.4.0**; the Aether pin is unchanged.

### Fixed

- Validate proposal intent drafts before accepting stage results, returning invalid
  kinds, requirement ids, image references, artifact paths and hashes to the stage
  for bounded correction without discarding its proposal. Accept `behavior` as an
  alias for `behaviour`, retaining `behaviour` in serialized ledgers.
- Intent stages with many approved images now stay within Aether's reference
  limits (16 attachments, at most 8 images). Approved artifacts attach first;
  remaining images keep their IDs, workspace paths and SHA-256 hashes in every
  stage brief for workers and reviewers to open and pass on with the unchanged
  ledger. Every approved image is still checked for changes before spawning.

### Documentation

- Record the Luna post-release comparison of Archon 1.5.1 against 1.5.0 (#426).

## 1.6.0

Released 2026-11-16.

Archon 1.6.0 requires **Aether 1.4.0**. The installer selects that release when Aether is absent; confirmed
updates pin it only for an older installation and otherwise use Aether's
normal update, without forcing a downgrade. Upgrade Aether and restart its daemon before
using the new worker policy and reference attachments.

### Added

- Approved intent: immutable operator words, artifact hashes and a per-requirement
  ledger travel with an item and its stages. Builds must account for every selected
  requirement, with matching reference and built images for visual promises. An
  independent vision acceptance stage judges the complete ledger; readiness is
  pinned to the head, tree and intent version, separately from code review and CI.
  Deviations ask with comparison pictures by default. Active operator directives
  can authorize proceeding, with one end-of-run deviations and assumptions page.
  Aether reference attachments are capability-gated, retaining image paths for
  older daemons; existing items without an intent retain their behavior.
- Stage clarification questions bypass message and escalation caps. Open questions
  appear in item and queue views, answers reach live stages, and a configurable
  timeout (30 minutes by default) records the fallback assumption. Revocable
  operator directives permit proceeding without waiting. Requests with an open
  direction can require a proposal before work starts.
- Strict scenario gates reject skipped, blocked or missing required substeps even
  when the scenario's overall result claims to pass.

- Worker model policy: a stage lead no longer clones its own model for its
  workers. `model_plan` takes `<stage>.workers` (up to four `{model|tier,
  effort}` choices, within model policy, like `<stage>.review`), and a
  pipeline declares its default in `[pipeline.workers]` (`tier`, `effort`,
  `max_parallel`): `adaptive` and `review` give balanced-tier workers at
  medium, at most 2 at once; `swarm` gives fast-tier ones. Archon sends it to
  the lead's Aether agent as `config.delegation_policy`, with the reviewers
  it owes exempt from the worker list but bound to the models its contract
  names (`exempt_roles = ["reviewer"]`, `exempt_models`), so
  an Aether that enforces it refuses a worker outside it; an older Aether
  ignores the field. Archon's delegation watchdog cancels a reviewer on a
  model outside `exempt_models`, so a lead cannot clone itself as a
  reviewer either. The stage contract states the worker rule, and
  `get_item` (and `archon show`) shows each delegating stage's policy.
  The policy is narrowed to the model policy in force at each spawn
  (effort capped at `max_effort`, a tier resolved to a permitted model under
  an allow or deny list), so a worker it prescribes is never one the
  watchdog would cancel. When no planned worker is permitted (an empty
  catalog, a restrictive allow or deny list), the workers fail closed and
  the review does not: the lead spawns with its reviewer exemptions and at
  most one worker, at effort low, on the cheapest permitted catalog model
  other than its own, or none: the delegation watchdog then cancels any
  child of it but a reviewer. Archon records a stage note that `get_item`
  shows.
  Items queued before the upgrade keep their plans and take the pipeline
  default; spawn requests stored before it are resent unchanged.

### Fixed

- The benchmark writes only configuration sections it overrides, so a
  comparison with an older release does not fail at startup on a new,
  unrelated default such as the clarification timeout.

- Archive failed stage agents once a pipeline run moves past them (#415).
- Preserve a spent provider’s exact quota reset time instead of truncating
  it to whole seconds (#416).

- Approved intent no longer gates ordinary items (#423). In the 1.6.0 release smoke the
  orchestrator turned a plain brief into a six-requirement ledger, so a one-model
  bench task failed for missing `requirement_results` and then for lacking an
  independent vision model, leaving its file a stub. Now the orchestrator files
  `approve_intent` only for reference images the operator attached to an inbox
  message. Archond checks each image against the digests Aether recorded for that
  message and writes the ledger's requirements itself, one visual match per image.
  The ledger must list every attached image once. Anything else is refused: a
  requirement the caller wrote, even beside an image, a requirement list, a named
  file path, an artifact written in the message, or a viewport, theme or state
  set on an image. A
  written ledger becomes approved intent only when the operator approves it at a
  proposal gate. A binding is stored with its requirement ids spelled out, never
  an empty list. Exactly one stage finishes the build: the one holding the ship
  record, otherwise the last work stage. That stage is shown the exact `requirement_results` it owes, one entry
  per id, and the statuses it may use. A status of `pass`, `done` or `met` counts
  as `implemented`. Any mistake in those results gets the one automatic repair
  (`[review] auto_repair`) instead of failing the item, and the repair note quotes
  the allowed values. Mistakes include an unknown status, empty evidence, a
  missing or bad visual pair, or a built image that is not there. A blocked
  requirement still fails. A validation-only pipeline's acceptance stage, which
  reports the results itself, is shown the same shape and gets the same repair.
  When no permitted, connected model apart from every builder can judge acceptance
  (a vision model only when approved reference images exist), the strongest
  permitted one judges it. The readiness report and item outcome say `acceptance:
  not independent`. `[review] independent_acceptance = true` restores the refusal.
- Operator mail no longer waits for long behind a hung orchestrator turn.
  Archon used to nudge such a turn after 10 minutes and interrupt it 5
  minutes later, at most 3 times per orchestrator. Now, once your message
  has been unread for 3 minutes and the turn has made no progress for 3
  minutes, Archon nudges the turn, and interrupts it, as Esc would, if it
  makes no progress in the next 2 minutes. A foreground command still
  running is first given 1 minute past the timeout it declared (at most 10
  minutes) and any other open tool call 4 minutes, so a long command under
  its own timeout is left alone. The fresh turn gets the waiting mail and a
  note naming the tool calls that were open, so the orchestrator can check
  and rerun them. The 3-interrupt cap is replaced by a limit of one
  interrupt per 5 minutes, each after a nudge of its own, and the operator
  is told each time one fires. Without mail, a turn silent for 30 minutes
  is nudged as before, and is interrupted if it makes no progress within 2
  minutes instead of 5.
- The orchestrator stall watch keeps nothing in memory any more. Every 30
  seconds it reads the turn from Aether's events, and its own last nudge
  and interrupt from the store, so a restart of `archond` forgets neither
  waiting mail nor a nudge already sent. Every tool event Aether records
  counts as progress, every open tool call is considered rather than only
  the newest, and Archon's own notes to the orchestrator are never taken
  for operator mail.
- A detached `archond` now leads its own session with no controlling
  terminal, instead of only its own process group. Before, a program it
  started that read the terminal was stopped by `SIGTTIN` and hung where
  it stood. That is how oh-my-zsh's daily update prompt, run by an engine's
  shell snapshot, hung an orchestrator tool call. An aetherd that archond
  starts again now has no terminal either. One that an `archon` command
  started still shares that command's terminal until Aether starts its
  daemon in a session of its own.

### Known follow-ups

- From #423: an `ask_operator` approval path for written ledgers, a structured
  named-path reference field, and quoting image-only operator messages.

- From #421: Aether daemon/engine session isolation, a conditional interrupt
  tied to the last turn event, and documenting the `watchdog` trigger in the
  orchestrator prompt. Session isolation is addressed by Aether 1.4.0 (#433 there).
- From #422: index/prune clarification history without capping questions;
  split long functions and avoid repeated case folding in image extraction;
  match a pending deviation's named directive when a later Proceed resumes it.
- From #422: independently discover required scenario steps, centralize
  acceptance augmentation, document Proceed in `operator-authority.md`, and
  tighten CLI/MCP escaping of verified pins. Remote/SVG references remain
  unsupported. Live visual judgment, compaction reattachment and annotation
  anchoring in the proposal iframe were not exercised by that change.

## 1.5.1

Released 2026-11-14.

A patch release on 1.5.0 that makes the orchestrator's Aether transcript the
one operator conversation, shown alike in the terminal UI, `archon chat` and
the phone app (#411), and fixes GitHub settlement, sealed git hooks and the
GitHub CLI check.

Archon 1.5.1 needs **Aether 1.3.1**: it is released with and tested on that
release, the first that serves the `conversation` feature that `archon chat`
and the phone app's chat read. The queue still runs on Aether 1.2.11 or
later and remote access still needs Aether 1.3.0 or later, but the chat
views need 1.3.1. The Aether protocol Archon asks for stays 24 and the
oldest it accepts stays 17; Aether 1.3.1 serves 17 to 26, as 1.3.0 did. The
daemon protocol stays 24 and the store schema stays 23, so a 1.5.0 store
opens unchanged. `archon update --yes` restarts archond, which must be 1.5.1
to answer the new `conversation` request.

### Changed

- One operator conversation: archond posts its notices, questions, reports,
  item outcomes, gates, merges, stage messages and command results into the
  orchestrator's Aether transcript as important entries, in order. The phone
  app's chat and `archon chat` now read that transcript's important entries
  (a new `conversation` request, with a long poll) and show exactly what the
  terminal UI's `/focus` shows. The separate quiet chat feed and its reply
  tracker are gone, and the orchestrator no longer says things twice. Older
  chat lines stay in `archon log`. `archon chat --progress`, `/progress` and
  `[chat] show_progress` no longer do anything: `archon log` shows progress.
  This needs an aetherd that serves the `conversation` feature. Restart an
  `archon chat` and reload a phone page opened before the upgrade, or they
  show no replies. A stage agent's `ask_user` question is posted, numbered,
  with how to answer it; the orchestrator's own stays in its transcript. A
  command archond applies itself, sent from `archon chat` or the phone (such
  as `/answer`, `/merge`, `/approve`, `/reject` and `/archon …`), is posted
  once as `**Operator:** <command>`, before its result. `archon chat`'s local
  read-only views, such as `/status`, and `/pause` and `/resume` are not
  posted (#411).

### Fixed

- A GitHub call that fails while one item's completed stage is verified
  (such as an old `gh` rejecting `baseRefOid`) no longer stalls the fleet
  event stream, so the other items keep settling and shipping. The stage
  stays live and is settled again with a bounded, growing wait, its item's
  blocker is told once and cleared when it settles, and a failed `gh` call in
  any other fleet event is reported and skipped. Contributed by @AmmarBattah
  (#402, #406).
- The bench's `archon` arm reads the orchestrator's answers from its
  transcript where archond serves the conversation, by 1.5.0's reply rules,
  and from the feed on 1.5.0 and older. A question-only trial no longer waits
  for the timeout and is graded on the real answer, not an empty one. A trial
  whose orchestrator is replaced ends as an error on either version (#413).
- `archon log --kind orchestrator` says that new orchestrator replies are in
  `archon chat`; the log keeps only those an older Archon recorded (#413).
- Check for GitHub CLI 2.63.0 at startup and in doctor, while keeping gh
  optional for local-only setups. Contributed by @AmmarBattah (mengsig/archon#401, #410).

### Security

- The daemon's sealed git now disables hooks defined in git config (Git
  2.54's `hook.<name>.command`) by name, not only hooks named like an event,
  for the worktree, `gh` and local receive-pack gits; a git command is
  refused when the hook names cannot be listed. Contributed by @AmmarBattah
  (#403, #407).

### Dependencies

- Bump `toml` 1.1.8 to 1.2.1 (with `serde_spanned`, `toml_datetime` and
  `toml_writer`) and `taiki-e/install-action` 2.88.0 to 2.90.1 in CI (#409).

## 1.5.0

A minor release for the unified Aether app (#377). archond speaks daemon
protocol 24: a gapless change stream and per-item history, a task graph and
run plans, items linked to GitHub issues and pull requests with a read-only
cache, issue import and an at-most-once comment outbox. Remote access is
served through Aether's `/archon` mount, where archond serves the 1.4.12
phone app again (same tabs and functionality, with a light facelift), paired
devices get roles, and an operator-role device has the operator's authority
from the app. Lessons cluster near duplicates and can be measured
against a holdout.

**Read [docs/upgrading.md](docs/upgrading.md#from-14x-to-150) before
upgrading.** The daemon protocol is 24 (was 23): `archon`, `archon mcp` and
archond must match, and `archon update --yes` restarts archond for you; the
Aether app may speak 23 or 24. The Aether protocol Archon asks for stays 24
and the oldest it accepts stays 17, so Aether 1.2.11 still runs the queue.
Remote access needs **Aether 1.3.0 or later**, which is released with this
version. The store schema is 23 (was 18): archond's first start migrates a
1.4.12 store through V19 to V23 in one transaction, forward-only. 1.4.12
refuses the migrated store and archond takes no copy, so back up `archon.db`
first. 1.4.12 also refuses the new `config.toml` keys and a `remote.json`
that names an observer. After upgrading, run `archon remote setup` again if
you use remote access. Devices paired before stay valid until revoked; pair
again from the Aether app a browser that paired on another hostname.

### Protocol

- Daemon protocol 24 (#379). `hello` accepts protocol 23 or 24 from the
  Aether app (`archon-web`) and an exact match from every other client; a
  refused app is told the range. `Welcome` adds `min_protocol_version`, the
  served `features` (`changes`, `task_graph`, `run_plan`, `item_history`,
  `item_filters`, `github_links`, `github_import`, `device_roles`) and the
  paired `device`. A cursor older than the kept history gets the new error
  `history_expired {first_seq, last_seq}`.
- `archon schema` prints the protocol as JSON Schema 2020-12, and `archon
  schema --out crates/archon-core/protocol.schema.json` writes the committed
  copy, which a test keeps current.

### Update

- Startup warns when free space on the data or worktree filesystem is below
  `limits.min_free_gb`, naming the free space and `archon gc` (or
  `archon gc --offline` if archond cannot start). The diagnosis does not
  run collection (#398). Troubleshooting also covers inspecting a lock holder
  before stopping it and retrying.
- When a shared store lock prevents startup, Archon identifies its holder when
  possible and offers to stop a verified holder and retry in a terminal (#398).
- `archon update --yes` from 1.4.x now finishes against the restarted
  1.5.0 archond. archond answered a `hello` at another protocol as a
  closing notice, which 1.4.x clients read as "archond is not running", so
  their updater waited out its 30 seconds and reported that no new archond
  answered. The refusal now carries the `hello`'s own id, which they read as
  a newer archond.
- The other way round, `archon` 1.5.0 reads a 1.4.x archond's refusal as
  "archond speaks another protocol" instead of "archond is not running", so
  it no longer tries to start a second archond beside it. An update
  interrupted before archond restarted is recovered as
  [upgrading.md](docs/upgrading.md#if-the-update-was-interrupted) says.

### Changes and history

- Every write of item, dependency, run, stage, gate, question, initiative
  and GitHub link state appends a change with a gapless `seq` in the same
  transaction (store V19, #381). `subscribe_changes` streams them in order
  from a cursor and closes a subscriber that falls a full buffer behind;
  `changes_page` reads them in pages. Changes are kept for 30 days or the
  newest 100,000, whichever keeps more, pruned hourly.
- `item_history` lists an item's state transitions and who made each: the
  CLI, the Aether app, an agent's tools or archond itself.
- `list_item_summaries` with `with_as_of` returns the summaries with the
  change `seq` they were read at, in one snapshot.

### Task graph, run plans and filters

- `task_graph` returns items as nodes, with their waiting reasons, operator
  gates, linked issue and pull request, and their dependency, initiative and
  stacked edges, read at one `as_of` (#382). It filters by repository,
  state, pipeline, priority, initiative, component and recently finished
  items, up to 2,000 nodes, and gives the same bytes for the same store.
- `run_plan` gives a run's frozen pipeline with its steer edits applied,
  and `settings`: each stage's and reviewers key's resolved model choices,
  effort and time limit, marked `default` or `override` (the model `tier` or
  `exact`), so a client shows what really runs. The store keeps a run's
  plan, marked `finished`, as it records the run finished, from the models
  and limits the run ran with, until the run's history is pruned; a run that
  finished before 1.5.0 has none and is `not_found`.
- `list_items` and `list_item_summaries` take `updated_since`, `before` and
  `text` (a title and brief substring).

### GitHub

- Items are linked to GitHub issues and pull requests in the store (V20,
  #384), backfilled from item origins and delivered pull requests. The
  watcher, ship and the operator (`link_issue`, `unlink_issue`) write links;
  `item_links` and `issue_items` read them, and item summaries carry
  `issue` and `pr`.
- A read-only cache of linked issues and pull requests (V21, #385), kept by
  a GitHub sync worker with conditional `GET`s: each object at most every
  five minutes (a closed issue daily), 50 reads a pass, within GitHub's rate
  limits. A linked pull request is watched until it is merged or closed,
  and its review decision and checks fill `PrRef`. `list_github_objects`
  reads the cache. A checkout whose origin cannot be read is skipped with a
  warning.
- `import_issue` and `archon github import owner/name#N` enqueue an issue of
  a registered repository once, under the key
  `github:<host>/<owner>/<repo>#<number>`: a repeat returns the first item.
  The issue's title and body are fenced as untrusted text that grants no
  authority.
- GitHub comments go through an outbox (V22, #386): each is recorded with a
  token before it is posted, and a worker checks the thread for the token
  before posting again, so a crash never posts a comment twice. `archon
  status` lists comments still pending. `github_reply` uses it.

### Remote access

- Archon is served through Aether (#383). `archon remote setup` now mounts
  archond on an Aether listener at `/archon`, publishes that listener as the
  one `tailscale serve` origin, writes `[remote] mounted_at` and
  `trusted_origins` into `config.toml`, and asks for one `archon daemon
  restart`. It needs Aether 1.3.0 or later and says so, stops with Aether's
  own reason while anything on the machine is published through Funnel,
  withdraws an earlier direct publication of archond, and reads before each
  step, so a rerun changes nothing and says so. It keeps Aether's pairing
  setting and writes through a symlinked `config.toml`. Archon ships its own
  phone app, served by archond; each daemon pairs the browser with its own
  device.
- Mounted, archond scopes its device cookie to `/archon`, accepts only the
  trusted origins and answers only loopback `Host` values on its own port.
- Paired devices have a role (#380): `operator`, the default and every
  device paired before, or `observer`, which only reads (`archon remote pair
  --observer`, refused by an archond that does not serve roles).
  `remote.json` moves to format 2 only once an observer is paired. An
  operator device's requests run with the operator CLI's standing; an
  observer's run with the Aether app's. Host administration stays CLI-only,
  and a revoked device is refused on its next request. Devices may read the
  change stream, history, task graph, run plans, links, model policy and
  initiative detail; operators may also steer and update items, and link,
  unlink and import issues. Daemon autonomy and authority checks still apply.
- The 1.4.12 phone app is restored and served by archond, reached from the
  phone through Aether's `/archon` mount (it opens at `/archon/`), with the
  same tabs and functionality. A light facelift (mostly CSS), and fixes that keep
  toasts clear of the composer and the worker from deleting other apps'
  caches, come with it.

### Security

From the audit in [docs/security/vnext-audit.md](docs/security/vnext-audit.md)
(#388) and the operator-device change that followed it.

- A device paired with archond as an operator has the operator CLI's
  standing: its chat lines can be cited for `request_authority`, and a host
  command typed in the app (`/archon`, `/answer`, `/approve`, `/merge`)
  runs as an operator command. Shared mode still refuses chat citations.
  Observers only read, a revoked device is refused on its next request, and
  host administration stays CLI-only. Each change a device asks for is
  logged with its id, name and role.
- **Pairing a device as an operator grants full operator power; revoke lost
  devices** with `archon remote revoke`.
- An Aether device's line counts as the operator's only when Aether stamps
  `origin.role == "operator"` on it; a missing or other role, or text in the
  line, confers nothing.
- An observer's `say` and `answer` are refused, and its relayed lines go out
  marked as chat, never as operator authority.

### Lessons

- Near-duplicate lessons in one scope form a cluster (V23, #387), and a
  contract or the orchestrator carries at most one lesson per cluster, so
  the injection budget is unchanged. The migration rewrites no lesson row.
- A lesson keeps its provenance (the item, its newest run and pull request,
  or the distilling run) and the number of distinct items behind it.
- `[learning] holdout_rate` (0 to 0.2, default 0) withholds that share of
  lessons by a stable hash, records each run's given and held-out lessons,
  and reports `holdout_lift` once both arms have 20 scored runs. Pinned
  lessons are never held out, and held-out runs never change promotion.

### Review

- A reviewer's verdict word reads as it says on every path, `structured`,
  summary JSON and the `VERDICT:` line: `changes_requested`,
  `request_changes`, `needs_changes`, `needs work`, `blocking` and `block`
  fail, and `lgtm`, `accept` and `accepted` pass, in any letter case with
  `_`, `-` and spaces alike. Such a fail beside a blocking finding was
  reported as a pass that lists one. A fail now always fails: one whose
  findings are all follow-ups no longer counts as a pass, so reviewers pass
  such a review. Any other word stays unreadable and fails, `passes`
  included, which used to read as a pass.

### Orchestrator

- A hung orchestrator turn no longer holds your messages for hours (#393). When a
  turn is still silent 5 minutes after the stall nudge, archond interrupts it,
  as Esc would, so the queued inbox, operator messages included, reaches a fresh
  turn; at most 3 times per orchestrator generation. Operator chat or an `@archon` request
  delivered to a turn silent for 10 minutes starts this at once instead of
  after 30.
- Effort sizing, an opt-in: `[models] effort_sizing = true` (default `false`,
  global only). Off, agents see 1.4.12's effort rules unchanged. On, one effort
  rubric, from `low` for lookups and mechanical edits through `x_high` for hard
  reasoning (root-causing a regression, concurrency or security analysis, a fix
  that failed twice), sizes
  every effort the orchestrator and stage leads choose. A reviewer plan's effort
  is then that reviewer's default instead of a floor, kept where the rubric
  leaves the diff open; otherwise the rubric decides, from `low` for a trivial
  diff to `x_high` for concurrency or security analysis, and the lead states the
  reason in one line whether it goes lower or higher, within `max_effort`;
  archond still cancels a reviewer on a model the plan does not name. A
  delegating stage's cost split in `get_item` and `get_stage` counts its agents
  by effort, whichever way it is set. The default model policy caps effort at
  `x_high`; set global `[models] max_effort = "max"` explicitly to allow `max`.
- The orchestrator no longer calls a user-facing build ready on the pipeline's
  success alone (#396). It first queues an independent validation item that
  `depends_on` the items that built it, `release-journey` when the build's
  journey manifest covers the outcomes and `e2e-strict` otherwise, every
  stage on a model the build did not use, and reports only that item's
  outcome. It never builds, runs apps or drives journeys itself.
  `[orchestrator] validate_before_handoff = false` turns the rule off.
- A split user-facing request carries user-outcome acceptance criteria in its
  briefs and one validation item that `depends_on` the rest and owns the
  end-to-end outcome (#397). The lead that records a change, and each team
  role, check it against the brief's outcome criteria and say which they
  could not check. The
  orchestrator's new `guide(topic=validation)` holds both workflows.

### Fixed

- A model named for a stage by `steer_item` on a waiting item is the model
  that runs. The steer kept the stage's tier, and dispatch resolved that
  tier again to another model: an `ask` steered to Haiku while paused ran on
  Sonnet. A named model is now an exact pin, on a waiting or a running
  item, and no tier, retry or quota reroute replaces it.
- A quota reroute that moves a stage to another model now says so in the
  feed and in the item's `provider_switch`, naming each stage and both
  models, also when it moved to follow the item's provider or
  when dispatch resolved a queued item's tiers to other models.

### Removed

- `archon remote setup --proxy-url` and `--local`.

### Documentation

- [docs/upgrading.md](docs/upgrading.md) covers the upgrade from 1.4.x, and
  [docs/README.md](docs/README.md) indexes every page.
- The vNext design is recorded in `docs/vnext/` (baseline, architecture,
  contracts, workstreams and the Noesis study), and the security audit in
  `docs/security/vnext-audit.md`.
- The model list in [docs/configuration.md](docs/configuration.md) now names
  `claude-code/claude-fable-5-2`, the Fable model Aether lists.

### Tooling

- Host CI slots now share Aether's FIFO queue, preventing newer Archon runs
  from bypassing waiting jobs. `sh scripts/ci-slot.sh --status` shows holders
  and queued commands.

## 1.4.12

Released 2026-11-04.

A patch release on 1.4.11 that has every delivered pull request lead with
what changed and the evidence for it. The body now opens with
`Risk level: <level>`, a terse "What changed" summary and a before/after
Evidence section of screenshots, tables and output, with the risk details
folded at the foot (#374, #375). Screenshots are kept on
`refs/archon/evidence/<item>/<commit>` of the same repository. A body too
long for GitHub is shortened to 60,000 characters, keeping the summary and
evidence whole; backslashes in table cells are escaped, and screenshot
links point at the repository the evidence was pushed to (#376). New tests carried from #342 pin that the ship checks
measure a run's own commits from its fork, not from a stale local base
(#371), and the 1.4.11 bench record's Luna cost sentence is corrected
(#373).

Archon 1.4.12 needs **Aether 1.2.11**: it is released with and tested on
that release. Aether 1.2.11 fixes agent names on its board and the
user-message highlight in its TUI and updates its dependencies; it serves
protocols 17 to 25, as 1.2.10 did, and keeps store schema 28. Neither the
installer nor `archon update` pins an Aether version; check with
`aether --version` and update an older one with `aether update`. The Aether
protocol Archon asks for stays 24 and the oldest it accepts stays 17. The
daemon protocol stays 23 and the store schema stays 18: a 1.4.11 store
opens unchanged, and going back to 1.4.11 needs no copy of the data
directory. The ship record's new `pr.summary` and `evidence` keys are
optional, so a record without them is still read; 1.4.11 ignores them.

### Ship

- Every delivered pull request now leads with `Risk level: <level>` and a
  terse "What changed" summary (the record's new `pr.summary`), then an
  Evidence section, then the record's `pr.body` as "Technical detail", with
  the Risk section and its reasons folded at the foot (#374). Evidence is a
  new `evidence` key of the ship record: `screenshot`, `table` and `output`
  entries, before and after where possible, or `{"none": "<why>"}`, which
  the body shows as "No before/after evidence: <why>". Entries are validated
  and capped, and one that cannot be shown is named with why. Screenshot
  files under `.archon/evidence/` are uploaded to
  `refs/archon/evidence/<item>/<commit>` in the same repository, never to the
  pull request's branch, so private repositories need no new credential; an
  upload that fails is said in the body and the summary and never fails the
  delivery. Refresh, retry and `onto` deliveries rewrite each section in
  place and keep the owner's text. `risk.captures` is still read and shown
  as screenshots. The authoring prompts ask for the summary and evidence by
  default (#375).
- A delivered body too long for GitHub is shortened to fit instead of
  left without its sections (#376). The limit is now 60,000 characters,
  not 65,536: the "Technical detail" text is shortened first, then the
  folded risk details, while the summary, the Evidence section and the risk
  section's wrapper stay whole, and the full text is kept in the run's
  summary. Backslashes in evidence table cells are escaped, so one at a
  cell's end no longer escapes its closing pipe, and an uploaded screenshot
  is linked on the repository the evidence was pushed to (`origin`, a fork
  in a fork workflow), not on the pull request's base repository.
- Tests carried from #342 (contributed by @D-Brammer) pin that the ship
  checks measure a run's own commits from its fork, not from a stale local
  base (#371): with the local `main` behind `origin`'s, a "no change
  needed" claim holds and a branch with no commit of its own still has
  nothing to ship. The fix itself shipped in 1.4.10 (#343, for #341).

### Documentation

- The 1.4.11 release bench record's sentence on Luna's cost is corrected
  (#373).
- The 1.4.12 release smoke gate is recorded in
  `bench/results-release-1.4.12/`. It fails on a confirmed Luna cost
  increase: $0.0597 per run on the release head against $0.0493 on v1.4.11
  (+21%), with Haiku within noise (+4%) and no fall in pass rate.

## 1.4.11

Released 2026-11-02.

A patch release on 1.4.10 that makes the review gate read verdicts and
records as reviewers meant them, and keeps stuck or locked-out stages
moving. A pass explained in prose is accepted (#351), but a pass followed by
"changes needed", "issues found" or "still broken" is held (#362). Luna
(Codex) reviewer verdicts are accepted the first time (#369), and a reviewer
result the gate cannot read goes straight back to its lead (#370). Every
failed review round of an attempt counts toward the cap (#353), and a record
that leaves out a reviewer which failed the change is refused (#340, #361).
A refresh skips its reviewer only on a review archond verified (#352), and a
base merge that changes no files keeps the review, so `archon merge` no
longer refuses it for "head moved" (#364). The ship gate's foreign-commit
check no longer exempts a commit a remote-tracking ref holds (#334, #348),
and a fast check's pass is reused for the same tree and command (#354). A
stage agent stuck in one tool call is interrupted and woken (#356, #365),
and an engine whose login failed is held and its agents woken once it works
(#355). Host CI slots default to 1 (#363), and four dependencies are bumped
(#366).

Archon 1.4.11 needs **Aether 1.2.10**: it is released with and tested on
that release. Aether 1.2.10 makes `status` answer within seconds on an
overloaded host, keeps its build cache under budget, and keeps a one-shot
agent's task open while its background jobs run; it serves protocols 17 to
25, as 1.2.9 did, and keeps store schema 28. Neither the installer nor
`archon update` pins an Aether version; check with `aether --version` and
update an older one with `aether update`. The Aether protocol Archon asks
for stays 24 and the oldest it accepts stays 17. The daemon protocol stays
23 and the store schema stays 18: a 1.4.10 store opens unchanged, and going
back to 1.4.10 needs no copy of the data directory. The new per-run review
record (#352) and the record of reviewers already sent back to their lead
(#370) are `run_review:<run>` and `review_restate:<stage run>` keys in the
existing key-value table, which 1.4.10 ignores. From 1.4.9 or later,
`archon update --yes` updates and restarts archond at once, keeping its stage
agents running.

### Review

- A passing reviewer whose summary states its verdict as `Verdict: pass.`
  followed by prose no longer has its structured pass refused (#351). The
  verdict reader took any explanation of a pass beyond a few plain success
  words, and any line after it, as taking the pass back, so a summary such
  as `Verdict: pass. No blocking findings…` failed the stage with "the
  review this pipeline declares is not on record"; in the 1.4.10 release
  smoke this forced 4 automatic repairs in 5 runs. Now a pass may be
  explained on its line and after it unless the text takes it back: a fail
  word, a second verdict, a negation or condition (`not`, `until`, `if`,
  `but`, …), a blocker nothing denies, or a `no` before anything but
  findings. A choice (`PASS or FAIL`), a hedge right after the verdict word
  and a pass beside a blocking finding are refused as before, and the
  refusal now quotes the verdict line it read.
- Luna (Codex) reviewer verdicts are accepted the first time (#369): the
  review contract no longer asks for a `VERDICT` line without a head, and
  the gate reads a JSON verdict that opens a summary under strict
  conditions. #351 had the contract tell the lead to have each reviewer end
  its summary with `VERDICT: PASS` or `VERDICT: FAIL` but not to name the
  commit on a `head:` line, and Luna reviewers, which Aether completes from
  their final text, appended that line to their JSON verdict. The gate read
  a JSON verdict only as the whole summary or its one fenced block, so it
  fell back to the line, found no `head:` and refused it; in the first
  1.4.11 release smoke this took 10 repairs in 3 Luna runs against 3 in 2
  on 1.4.9, and 48% more cost. The contract now says a reviewer that cannot
  set `structured` makes the JSON its whole summary, as Luna wrote it on
  1.4.9. The gate also reads a JSON verdict that opens the summary on lines
  of its own with text after it, when that text holds no `{` and no fenced
  block, any final `VERDICT:` line agrees, and nothing in it takes a pass
  back as text after a pass line would. A `head` or `base` a summary JSON
  verdict leaves out or null is taken from a `structured` without a
  verdict, else from the summary's `head:`/`base:` lines, and a line naming
  another commit is refused. A fail whose findings are all follow-ups stays
  a fail when its `structured` or summary JSON lists a blocking finding,
  and a stage verdict whose summary opens with JSON stating another verdict
  or a blocking finding no longer passes.
- A reviewer result the gate cannot read goes straight back to its lead
  the moment that reviewer completes, not into a repair of the whole stage
  after the lead finished (#370). archond interrupts the lead's turn and
  sends one bounded note naming the reviewer, why its result does not count
  and the exact JSON its replacement must return; the lead delegates that
  replacement and names it instead. Each reviewer is named once, a stage
  attempt gets at most two notes, a resumed attempt is never interrupted,
  and the note reads nothing as a verdict the gate would not read. A
  `verdict`, `result` or `status` that is exactly
  `approve_with_nonblocking_finding(s)` or `pass_with_nonblocking_finding(s)`
  reads as a pass, with every check of a pass: a blocking finding beside
  it, a missing head or a head that is not the branch's still refuse it. A
  lead holding a strict review is told to delegate all N reviewers itself,
  even in a repair, as an earlier run's reviewers count for nothing, and a
  reviewer that cannot set `structured` is told its last message is the
  JSON alone, with no `complete_task` word or YAML. In the 1.4.11 re-gate
  these unreadable results, in shapes #369 did not cover, still cost Luna
  runs a repair each.
- A review's pass followed by prose that takes it back is held, not read as
  a pass (#362): "Verdict: pass. Changes needed in X", "… Issues found: …",
  "… Still broken on Y", "… CI is red" and the same on a later summary line
  now read as no verdict, so the gate refuses the review with the quoted
  line. Denials ("no issues found", "nothing is broken", "non-blocking
  issues noted") still pass, and every other form reads as before.
- Every failed review round of a stage attempt counts toward the cap of
  three, once, even one whose reviewer event archond missed (a lost wakeup,
  a restart, a result not readable yet) (#353). The tally added only the
  reviewer an event named, so a review-fix loop could run past the cap. Now
  each reviewer event, and the lead's completion when it owes a review,
  rereads every settled child of the attempt not read before. A result
  Aether cannot show yet fails the event or the settle so it is retried,
  rather than being skipped; an attempt that resumes a kept lead records
  the children the lead already held and counts only later ones; and rounds
  keep the order Aether created their reviewers in, so a fail read late is
  not labelled the latest round in the escalation.
- The review gate refuses a record that leaves out a reviewer which failed
  the attempt's change (#340, fixed in #361). A lead could name only its
  passing reviewers, and the gate accepted the record even when another
  reviewer of the same attempt had failed the final head. Now the gate
  reads, from Aether, every settled reviewer of the attempt that the round
  tally lists and the record does not name, and each fail stands as a named
  fail would: a fail of the final head is refused, naming the reviewer and
  the head; a fail of an earlier head is answered by a pass that reads past
  it; a fail of an amended commit needs a whole-change pass. A fail listing
  only follow-ups reads as a pass, as #346 defined; a fail with an empty or
  missing findings list stays a fail. Left-out reads never count toward
  coverage. A woken or resumed lead is held only to its own attempt's
  reviewers, and a left-out result Aether cannot show refuses the review.

### Refresh and merge

- A refresh skips its reviewer only on a branch whose review archond itself
  verified (#352). The waiver trusted a passing review claimed by any
  completed stage holding the ship record, so a stage that owed no reviewer
  (the `performance` pipeline's `optimize` stage, the `refactor` pipeline's
  `refactor` stage, or a custom pipeline's stage after its review) could
  claim one unchecked and let a clean refresh ship with no reviewer. Now
  archond records, per run, the branch head and tree its review gate held
  a pass to, and a refresh waives its reviewer only when that record names
  the shipped commit and tree. A run recorded before this has no such
  record, so its refresh keeps one reviewer; nothing else changes in the
  store.
- A pull request whose head moved after its review only by archond's own
  base merges merges without a new review (#364). `archon merge`,
  `request_merge` and the merge gate carry the review over when every
  commit since is a merge of a commit GitHub's base holds whose content is
  git's own clean merge, or the branch's own tree over the landing of a
  recorded stack parent head the review read on top of (a parent
  squash-merged and merged over, a refresh in place, a recreated base of
  the same tree). The merge record, the question and the result say the
  review carried over and why. A resolved conflict, a change added in a
  merge, a plain commit or a merge of anything the base does not hold is
  still refused, now with the reason.

### Ship gate

- A commit made under another identity no longer ships just because some
  remote-tracking ref holds it (#334, fixed in #348). The delivery's
  identity check, and under the attribution policy `none` its attribution
  check, exempted every commit any remote branch held, so a commit fetched
  from a pull request's `refs/pull/N/head` or another remote's branch and
  merged in shipped unrefused. Now only commits `origin`'s head of the
  item's base holds, or of the repository's own base (which a stack's other
  parents may bring in ahead of the first parent's branch), are exempt; an
  item stacked on a reviewed pull request is still held to that pull
  request's base as GitHub shows it at delivery.
- The ship gate's fast check no longer runs again on a tree it already
  passed (#354): archond keeps each pass by the git tree id and the exact
  expanded command, and a later delivery of the same tree whose check
  expands to the same command reuses it. A pass is kept only once the
  delivery proved the worktree still holds the checked tree after the check
  ran, so a check that edits a tracked file keeps none; a failure is never
  kept, another tree or command runs the check, and restarting archond
  forgets every pass.

### Stage time

- A stage agent stuck in one tool call is found and woken (#356). On
  2026-11-01 an implement agent sat 85 minutes in a Bash call that never
  returned, and the stage watchdog never fired: a live engine counted as a
  turn in flight, Aether's minute-by-minute lease renewals kept its
  `last_event_at` fresh, and the orchestrator's messages delivered to the
  agent counted as events. Now, once archond's stream has heard nothing of
  a running tree for `limits.hung_tool_minutes` (default 20), the watchdog
  reads the lead's newest tool and turn events from Aether. A call with no
  outcome and nothing of the agent since for that long
  (`limits.hung_check_minutes`, default 60, for a known long check such as
  `make ci` or `cargo test`) has its turn interrupted, and the same agent is
  woken with a note naming the call. A second hang in the same stage run,
  at least the limit after the interrupt, stops the stage as an
  infrastructure failure, which `limits.infra_retries` retries; neither
  counts against the model. Each step posts a stage `info` message to the
  orchestrator. Calls to Aether's own waiting tools and resumed kept agents
  are left alone, and mail arriving no longer counts as activity on
  archond's stream.
- The hung tool-call watchdog no longer stops its sweep on a corrupt
  `hung_tool:` mark (#365): the bad mark counts as one earlier wake of its
  stage run alone, and the sweep goes on. The mark is now written before
  the agent is interrupted and woken, so a failed write wakes nothing and a
  wake never lacks its mark. `gh run watch` and `gh pr checks --watch` get
  the long check limit (`limits.hung_check_minutes`); plain sleeps keep the
  default.

### Engines

- An engine whose login fails no longer fails every running item (#355). On
  2026-10-31 an OAuth outage of one engine failed each item that ran on it,
  and each needed a retry by hand: a login failure waited 5 minutes but
  spent `limits.infra_retries`, so the second was final. A stage agent that
  fails on its engine's login now holds that engine: its stage waits, no
  new agent starts on it, and one `Blocker` says so. Archon probes the
  login, waiting longer each time up to 30 minutes, and once it works it
  lifts the hold with one line and wakes the same agents, each once, with
  their context and their deadline moved by the wait. Login failures spend
  no infra retry and are no model evidence; other engines keep dispatching.

### Development

- `CI_HOST_SLOTS` now defaults to 1, not 2 (#363): one full `make ci` runs
  at a time on a host, as two at once stalled a 12-core PC.
  `CI_HOST_SLOTS=0` still disables the slots and any other whole number
  sets their count.
- Dependency bumps (#366, from Dependabot's #357 to #360): `rusqlite`
  0.40.2 to 0.41.1 (bundled SQLite through `libsqlite3-sys` 0.39.1),
  `sha2` 0.10.9 to 0.11.1, `rustix` 1.1.5 to 1.1.6 in the lockfile, and
  `taiki-e/install-action` 2.87.30 to 2.88.0 in GitHub CI.

## 1.4.10

Released 2026-11-01.

A patch release on 1.4.9 that cuts review and refresh time. Review loops
converge: only blocking findings fail a verdict, a fix is re-reviewed by one
reviewer, and a third failed round escalates (#339, #346). A refresh reviews
only its merge, ends at once when there is nothing to merge, and runs on its
own 30-minute timeout (#344). Archon can now review a contributor's pull
request, a fork's included, and merge it at the head its reviewers passed
(#298, #301). A stale local base no longer fails a "no change needed" item
(#341, reported by @D-Brammer), and a stage agent stopped at its deadline is
woken once to commit and report (#347).

Archon 1.4.10 needs **Aether 1.2.9**: it is released with and tested on that
release. Aether 1.2.9 holds only TUI fixes and a docs page over 1.2.8, with
no change to its daemon or protocol: it serves protocols 17 to 25. Neither
the installer nor `archon update` pins an Aether version; check with `aether
--version` and update an older one with `aether update`. The Aether protocol
Archon asks for stays 24 and the oldest it accepts stays 17. The daemon
protocol stays 23 and the store schema stays 18: a 1.4.9 store opens
unchanged, and going back to 1.4.9 needs no copy of the data directory. From
1.4.9, `archon update --yes` updates and restarts archond at once, keeping
its stage agents running; from 1.4.8, follow the 1.4.9 upgrade note below.

### Pull requests

- Archon reviews and merges any pull request, a contributor's fork included
  (#298, #301). Archon could deliver into an existing pull request but never
  merge one it did not open, and refused a fork's outright. A built-in
  `review` pipeline, queued `onto: {pr: <n>}`, reviews the pull request at
  its frozen head and commits or pushes nothing, so `onto` may name a fork
  or a repository the operator cannot push to. When its reviewers pass,
  archond records the exact head they passed, a key no agent can write.
  `request_merge` and `archon merge` of that item then merge the pull
  request only while GitHub still shows that head with every check green
  (no acknowledgement or waiver), by the repository's usual method pinned
  to the head, so GitHub credits the contributor; a head that moved since
  is refused naming both commits. An item that `depends_on` a passed review
  starts from the reviewed head and opens its own pull request into the
  same base, shipping those commits unchanged beneath its own. Nothing is
  ever pushed to the contributor's branch, an item delivered `onto` an
  owner's pull request is still never merged, auto-merge never applies to a
  reviewed one, and a review item cannot be refreshed: queue a new review.

### Refresh

- A refresh only merges its fresh base, and is reviewed and bounded so
  (#344). Last week refreshes took 60 to 330 minutes each, ~900
  stage-minutes in all: the refresh copied the owner's whole brief as work
  to do, ran on the pipeline's long timeouts, and owed a fresh whole-change
  review, so a new reviewer re-read the whole feature and the refresh became
  a fix loop. Now its brief asks for the merge, conflict resolution and
  green checks only, with the owner's brief quoted as read-only context and
  other findings left as follow-ups. When the branch head is the commit a
  passing review held, Archon previews the merge with `git merge-tree`: a
  clean merge, or one conflicting only in changelogs or in top-level or
  `docs/` Markdown, reStructuredText, AsciiDoc or raster images, owes no
  reviewer (that review stands, and the refresh fails if it changes code
  beyond the merge); a code conflict owes one reviewer of the resolution,
  read from the merge's first parent. A branch that moved since its review
  keeps the owner's review level, read whole. A refresh whose branch already
  holds the base commit when it is dispatched ends at once, with no checks
  or reviewer, saying there was nothing to merge. Each refresh stage gets
  `[limits] refresh_stage_timeout_minutes` (default 30) unless the request
  names a timeout.

### Review

- Review loops converge (#339, #346). Loops that did not cost ~565
  stage-minutes in a week: items failed 7 to 16 rounds, each a fresh
  reviewer reading the whole diff with no definition of what blocks and no
  cap, so each found new nits. Since 1.4.9 every re-review also read the
  whole change again, so a `strict` review replaced all three reviewers
  after each fix (one smoke trial delegated nine medium reviewers and ran
  out of time). Now:
  - Reviewers mark each finding `"blocking": true` or `false`. Blocking
    findings are correctness bugs, security or safety issues, failing or
    missing tests for changed behaviour, and broken documented behaviour,
    as the brief narrows or extends them; the rest are follow-ups listed in
    the pull request. A `fail` whose every finding is marked non-blocking
    counts as a pass, and only blocking fails count as rounds. A finding's
    `"blocking"` mark outranks its `severity`, which decides only for a
    finding with no mark.
  - On a blocking fail the lead lets the reviewers still reading finish
    before it edits, instead of cancelling them, so one fix answers every
    finding. The fix is re-reviewed by one new reviewer given the fix
    commits and the open findings, which verifies they are fixed without
    regressions; no new whole-change read is asked for. The gate owes the
    level's reviewers once as whole-change reads (a pass, or a fail whose
    findings were fixed) and one named pass of the final head, whole or as
    a delta from a commit a named reviewer read the change up to, and the
    record names them all. A pass of an earlier head holds beside them as
    an anchor. A delta whose `base` is its own head read an empty diff and
    is refused, as is a pass short of the final head. A `strict` review
    takes three only for its first whole-change read. The reviewer effort
    floor (#329) is unchanged.
  - At the third failed round in one stage attempt Archon stops the stage
    with an `ESCALATE:` failure listing the open blocking findings, each
    with its place and remedy, which hands the item to the orchestrator; a
    lead that settles before the cancel lands, or a stall found before or
    after, still ends in that escalation. The fourth-round operator notice
    is gone.
  - The stage contract says a passing check of a tree holds for any later
    head with that tree, and that after a passing full check a diff of only
    prose or raster images that no build or test reads needs only the link
    and notice checks. `CONTRIBUTING.md` lists those files for Archon
    (`*.md`, `*.markdown`, `*.rst`, `*.adoc`, `CHANGELOG*`, PNG, JPEG, GIF,
    WebP); pipeline prompts, docs scripts and pages a test reads keep the
    full `make ci`.

### Stage time

- A stage that reaches its deadline no longer loses its agent's context and
  uncommitted work (#347). When Aether stops an agent at its stage deadline,
  Archon wakes the same agent once, with 10 more minutes, to commit what
  works and report; this is no model failure and spends no infrastructure
  retry. A refused wake, a second deadline or any failure of the woken run
  ends the stage as before, with no fresh agent. With a fifth of a stage's
  time left, the sweep warns its agent once to commit what works and run no
  check it cannot wait for.
- Work and team stage contracts, the `direct`, `adaptive` and `swarm`
  implement and build prompts, and the automatic repair note say to run
  checks in the foreground and never end a turn while one runs (#347):
  Archon reads the end of the turn as the stage's result, so runs that ended
  their turn while `make ci` ran in the background were refused and
  restarted.

### Fixed

- A stale local base branch no longer fails a "no change needed" item or
  inflates a change (#341, reported by @D-Brammer, fixed in #343). In `pr`
  mode items fork from the freshly fetched `origin/<base>`, but the delivery
  checks counted from the local `refs/heads/<base>`, so a no-change item
  failed with "holds N commit(s) beyond" when the local base was N commits
  behind. Those checks now count from the commit the run forked from,
  recorded at dispatch, or from a newer `origin/<base>` the run took in; the
  local base only when no fork was recorded. The fast check's list of
  affected files starts at the newer of the local and `origin`'s base. After
  the fetch at dispatch, and at each mirror refresh, archond also
  fast-forwards the registered checkout's local base to `origin/<base>` when
  it is strictly behind, so the orchestrator's mirrors follow the fresh
  base. It never resets, rebases, stashes or forces: a base that is ahead or
  diverged, being rebased or bisected, or checked out with a change to a
  tracked file or an untracked file where the move writes stays where it is,
  and the operator is told why once.

### Development

- `make ci` shares the host with other heavy CI runs: it first takes one of
  `CI_HOST_SLOTS` (default 2) host-wide slots, a `flock` on
  `${XDG_RUNTIME_DIR:-/tmp}/heavy-ci/slot-<i>.lock`, the same contract
  Aether's `make ci` keeps, and says once that it waits when all are taken.
  Four or five stages and their reviewers ran `cargo test` at once on a
  12-core host, and the load failed `make ci` on timing flakes that then
  reran in full. The slot is released however `make ci` ends;
  `CI_HOST_SLOTS=0` turns it off and `make ci-checks` runs without one.
  GitHub CI is unaffected (#345).
- The daemon test
  `status_answers_with_progress_and_changes_wait_while_recovery_runs` no
  longer fails under load (16 of 104 runs did). It gave each `status` during
  recovery 1 s; it now allows 30 s. What it proves is unchanged: the first
  `status` comes while the test holds the run table, so recovery cannot
  finish, and a `status` that waited on recovery still never answers (#345).

## 1.4.9

Released 2026-10-31.

A patch release on 1.4.8. "Update and restart" no longer hangs the terminal
(#335): archond restarts at once while Aether and its stage agents keep
running. Stage agents get more time and are told their deadline, stop only
the processes they started, and can keep a server up for a later stage;
archond cleans up the `lavish-axi poll` processes and Compose stacks that
items left behind (#321, #323). The mobile web app renders Markdown safely
(#319), the README gains a get-started section driven through the chat
(#322), reviewer effort is a floor and verdicts are read by one tolerant
parser, short ship hashes are accepted, and a stage agent Aether blocked for
inspection is resumed.

Archon 1.4.9 needs **Aether 1.2.8**: it is released with and tested on that
release. Neither the installer nor `archon update` pins an Aether version.
The installer installs the latest Aether release only when it finds no
`aether`, and keeps one it finds. `archon update` runs `aether update
--yes`, which installs the latest release, only on a confirmed update:
after a yes, or with `--yes`; `--check`, `--requirements`, `--no-restart`
and a declined question leave Aether as it is. Check with `aether
--version` and update an older one with `aether update`. Aether 1.2.8
serves protocol 25 (was 24) and still serves 17 to 24; Archon keeps asking
for 24 and accepting down to 17, so neither constant moves. Protocol 25
only adds a `credentials` exhaustion class, which Aether shows a client on
24 as `usage_limit`. The daemon protocol stays 23 and the store schema
stays 18: a 1.4.8 store opens unchanged, and going back to 1.4.8 needs no
copy of the data directory.

**Upgrading from 1.4.8**: the 1.4.8 updater still runs its own restart,
which waits for every running stage agent to finish, up to 30 minutes
(#335). Run `archon update --no-restart` first, which installs 1.4.9
alone, then `archon update --yes`: the new archon restarts the 1.4.8
archond in about 10 seconds, keeping its stage agents running, runs
`aether update` (the latest Aether, 1.2.8 at this release) and renews the
orchestrator. An update from 1.4.8 already waiting can be ended with
Ctrl-C. From 1.4.9 on, `archon update` and its yes restart archond in
seconds, keeping Aether and its stage agents running; the #335 entry under
Fixed says when a busy archond restarts later. A new Aether runs only once
its aetherd restarts. In dedicated mode, when archond runs the new archon
before the update returns, the update asks it to restart Archon's own
aetherd in the background after its stage agents finish, as `--wait` and
`--requeue` allow. An archond that restarts only later is not asked:
whenever that aetherd still runs the old Aether, `archon daemon restart`
restarts it. In shared mode, restart your aetherd yourself.

### Cleanup

- archond runs at most one `lavish-axi poll` per report, and stops it once
  the report settles: its session ended, its item ended, a newer page of
  the same title replaced it, or 24 hours passed since it was shown, even
  while a gate waits on it (answer that in the chat). Reports
  without an item, such as the orchestrator's merged pull request pages,
  were followed forever before, and every restart started their polls again
  (#323, #321).
- archond tears down the Docker Compose stacks an item's worktree started
  when its run ends, before a fresh retry sets its worktree aside, and
  before the worktree is removed; no run starts in that worktree, a retry's
  included, until it is done, and a worktree another live item (a restack
  fix or refresh) still works in is left alone. Only projects whose every container runs from
  inside that worktree, with symlinks resolved, are touched: archond checks
  that again just before it acts, stops and removes only the containers it
  checked, and removes the project's networks once none of its containers
  is left. Volumes are always kept: Docker cannot tell whose a volume is
  when another checkout reuses the project's name. Without Docker it does
  nothing. `[worktrees] docker` names the CLI (#321).
- `archon doctor` lists the Compose stacks left in worktrees of items that
  ended, and the `lavish-axi poll` processes beyond the reports archond
  follows, each with the command that clears them; a project that runs from
  more than one item's worktree gets no `down` command, which would stop
  every one of them (#321).
- Stage agents working in a worktree are told to stop every server and
  Compose stack they started before they finish, unless the agent or brief
  that gave them the task asked to leave it running; then they report what
  still runs and how to stop it (#321).

### Stage time

- Built-in stages that build and test get longer timeouts: `direct`'s
  `implement` 180 minutes (was 60, now as long as `adaptive`'s `build`),
  `e2e-testing`'s `setup` and `swarm`'s `plan` 120 (were 60), and
  `agent-testing`'s `plan`, `code-audit`'s `scope` and `refactor`'s
  `review` 90 (were 45, 45 and 60). An ordinary change with a full check
  and a reviewer no longer runs into a hard stop at an hour. The deadline
  still stops the stage when it passes.
- Every stage agent's contract names its deadline: the time Archon stops it
  and every agent it delegated to, and how many minutes after its start that
  is, with an item's own `stage_timeouts` applied. A `work` or `team` stage
  in a worktree is told that, if its task has it commit, it commits each
  working step as it goes, so a retry builds on it. An
  agent resumed for a fix is told its new deadline with the findings.
  Before, an agent saw its deadline only if it asked Aether.

### Review experiments

- A reviewer's ad-hoc experiment (a mutant, probe or repro) that times out
  is inconclusive, never a finding or a detection on its own, and one that
  compiles gets `timeout 120s` instead of 30s. A timeout counted as
  detected before, so a mutant or repro whose build ran past 30 seconds
  was reported as a hang it never showed.

### Stage processes

- Every stage contract tells the agent to stop only processes it started,
  by the PID it recorded, its process group or its Compose project, and
  never by name or pattern (`pkill`, `killall`, `pgrep -f … | xargs kill`):
  agents run as the operator's user, so such a kill reached the operator's
  archond and aetherd and every stage they ran. A delegating agent passes
  the rule on to its children.
- `e2e-testing`'s setup writes a `stop.sh` that stops what `start.sh`
  recorded and nothing found by name, and setup and e2e confirm that none
  of those recorded processes or containers still runs, not that nothing
  runs at all. `agent-testing`'s plan records stop commands the same way.
- A stage can keep a server up for a later stage of its run by starting it
  under `setsid` and writing its PID to `.archon/services/<name>.pid` in the
  worktree it works in, a team role's own included. The stage-end reap
  spares that process, the process group it leads and its descendants while
  the run goes on (not a group it only joined, which `cmd &` shares with
  the engine's every stray), and the run's end reaps what still runs from
  the worktree. Before, the reap stopped every process a stage left, so
  setup could not hand a running app to the next stage. A malformed PID
  file keeps nothing. The PID files do not count as a change when the run
  ships, and a team role's are left out of the commit Archon makes of its
  uncommitted work, so two roles can declare the same name.

### Mobile web app

- Markdown renders in the mobile web app: chat bubbles and feed lines,
  stage summaries and errors, question text, notifications and item
  briefs show headings, emphasis, code, lists, task lists, quotes, tables
  and links instead of raw `**` and `#`. The renderer has no dependencies
  and builds every node as text, so raw HTML shows as written, links allow
  only `http`, `https` and `mailto` (opened with `noopener noreferrer`),
  and images become links that never load (#319, by @AmmarBattah in #327).

### Agents

- A ship record whose `commit` or `tree` is an abbreviated hash, as
  `git commit` prints one, is resolved in the run worktree and stored in
  full instead of failing the run; only a prefix that names no single
  object of that type is refused, and the refusal says so.
- The automatic repair asks only for what was refused: a refused ship
  record alone gets a note to hand in a new record with full hashes and
  change nothing, and a reviewer only when the stage owes one. A delivery
  refused for what the record stage can fix in its worktree (uncommitted
  changes, a tree that is not the record's, files that must not ship, a
  foreign commit identity or an attribution trailer) is now repaired too; a foreign identity is still
  refused until the commits carry the repository's own.
- An infrastructure failure wakes the failed agent in place, with a note
  that names the failure and its new deadline, when Aether still has it; it keeps its worktree
  and history. A fresh agent starts only when Aether refuses the wake, and
  a wake that took does not use up the stage's infrastructure retry. A
  failure that names a passing cause (an unavailable engine, a rate or
  usage limit, a refused login) is retried after 5 minutes, with the
  deadline moved by the wait.
- A stage whose agent Aether holds `blocked` (a usage limit, credentials)
  or waiting on an approval is no longer timed out: its deadline is moved
  on while it is held.
- A stage agent that Aether `blocked` for inspection no longer sits idle
  until its deadline. Aether does this when a command's outcome was lost,
  as when an older aetherd restarted mid-command. Once the stage has been
  silent for `limits.stall_minutes`, with no gate or question open, the
  agent gets a note to check the state before it repeats the command, and
  is resumed. If Aether refuses the resume and the agent is still blocked,
  the stage fails as infrastructure at once, so its infrastructure retry
  wakes or replaces the agent. While the watchdog is on, an inspection holds the deadline like
  any other hold.
- Some holds have no cause Aether names: not an approval, a usage limit or
  credentials. When such a hold has been silent for
  `limits.stall_fallback_minutes`, with no gate or question open, the
  orchestrator is told once. The stage is never stopped for it.
- A Claude Code stage under a subscription login no longer gets Aether's
  hard dollar cap. Archon detects the login from the 5-hour and weekly
  usage windows Aether reports for it, when they are fresh and have headroom
  left. The dollars it would be stopped on are list-price, not billed. Its interim usage is not refused as
  unaccounted either. Its cost is still recorded and shown, and Archon's
  ledger budgets still count it. When Archon cannot tell whether a Claude
  Code login bills, the cap stays, and a stop on it is labelled "notional
  cost".
- A kept agent resumed for a later attempt, or a failed one woken, gets an
  Aether cost cap of what it was charged so far plus its new grant. The
  cap read that spend from stage costs Archon never stored, so it was the
  grant alone and could stop the agent soon after it went on.

### Fixed

- "Update and restart" no longer hangs the terminal (#335). After a yes, at
  launch or with `archon update --yes`, archond restarts at once while Aether
  and its stage agents keep running (the `--keep-aether` restart), and the
  new archond takes up their stages; the update then renews the
  orchestrator and opens what you ran against the new archond, in seconds.
  Before, the restart waited for every running stage agent to finish, up to
  30 minutes, and 1.4.7 also ignored Ctrl-C there. A restart that keeps
  Aether now waits only for archond's own spawns, merges and deliveries; the
  update waits 30 seconds for it at most, and an archond still busy then
  restarts by itself once they end, or gives up at `--wait`, which the
  update says before it returns. An archond older than 1.4.9 still waits
  for its agents, so the update gives it 10 seconds and has it restart
  anyway, keeping them running. A new Aether
  restarts Archon's own aetherd in the background, after its stage agents
  finish, when archond runs the new archon before the update returns;
  otherwise `archon daemon restart` does it. Ctrl-C at launch exits instead of opening the old archon. The
  question no longer says it waits for running agents, and the install
  report names no commands to type. The update from 1.4.8 still runs 1.4.8's
  own restart: to skip its wait, run `archon update --no-restart`, then
  `archon update --yes`, which restarts the 1.4.8 archond in about 10
  seconds. `scripts/simulate-update.sh` runs both updates end to end in a
  sandbox with a stage agent running.
- Stage gates and delegated reviews read verdicts with one tolerant
  parser: a structured `verdict` key, whatever it holds, then a structured
  `result` or `status` that opens with a verdict word or a `VERDICT:`
  label (an unreadable one counting as fail), then the summary's last
  `VERDICT:` line at column 0 outside block
  quotes (and the lines that continue one) and fences, in any letter case and
  through markdown emphasis (`**Verdict:** PASS`), with `passed`, `approved`,
  `failed` and `rejected` read as pass and fail. A test stage that passed
  with `{"findings": []}` and `**Verdict:** PASS` in its summary no longer
  fails its gate, and a reviewer whose `structured` gives no verdict is read
  from its summary, its `head:` and `base:` lines only at the top level;
  a review whose `structured`, summary JSON or `head:`/`base:` lines name
  different commits is refused, a structured verdict included. A summary's JSON verdict counts only in a column-0
  fenced block, never an example nested in a list, indented or quoted. An unreadable verdict, a choice or hedge such as
  `PASS or FAIL`, `PASS, but two failed` or `PASS (pending fixes)` included
  (any word between the verdict and a `—`, `:` or `.`), or a pass
  explained in anything but plain success words and numbers
  (`PASS — all 214 tests pass` counts; `PASS — merge only with green CI`
  does not), or followed in the summary by any line but `head:` and `base:`,
  still counts as fail,
  and the refusal now quotes it. A structured pass beside a summary
  whose final `VERDICT:` line or JSON verdict (`verdict`, `result` or
  `status`) does not pass counts as fail too, and so does any pass beside
  a finding of `blocking`, `blocker`, `critical` or `high` severity in
  `structured` or the summary's JSON; a summary written as the
  `{summary, structured}` arguments has its inner summary read too.
- A reviewer plan's effort is a floor, not a ceiling. The delegation
  watchdog cancelled a reviewer delegated above the planned effort in the
  middle of its review, and let one below it run, which is how
  thirty-second low-effort reviews passed. A reviewer at or above the plan,
  up to the model policy's `max_effort`, now runs; one below it is
  cancelled as it spawns, before it does work, with a message naming the
  floor, and the contract states the floor so the lead delegates at it.
  Reviewers no plan names are asked for at least medium effort, and at
  least high when the lead rates the change's risk medium or high, whatever
  `[review] default_effort` says, within the policy's cap. A re-review after
  a fix now reads the whole change from its base, in the contract and in
  the `adaptive`, `swarm` and `direct` prompts; Archon still counts delta
  reads.

### Documentation

- A "Get started in the chat" section in the README and a
  [getting started](docs/getting-started.md) walk-through: registering a
  repository, its settings and `/answer` confirmations, queueing, watching
  and merging work, standing directives, Lavish review pages, `/watch`,
  `/questions` and `/lessons`, all from the orchestrator's chat (#322).

### Tests

- Three tests that failed under load are de-flaked: the slow-start wait
  test logs steadily for 3 s against a 2 s silence limit, the full-check
  limit test gives its command 3 s, and three fake `gh` scripts are written
  so that a fork on another test thread cannot hold them open (#332).

## 1.4.8

Released 2026-10-29.

A patch release on 1.4.7 that brings the mobile web app with `archon remote
setup` (#312), and the companion fixes of the end-to-end sweep: bounded
storage with history retention, restacks over squash- and rebase-landed
dependencies, message caps that keep a stage audible, steer regrants that
reach delegated helpers, event pump recovery from expired history, an
engine login check in the doctor, and an `archon update --yes` that
restarts the orchestrator.

Archon 1.4.8 needs **Aether 1.2.7**: it is released with and tested on that
release, which the installer and `archon update` install. The Aether
protocol Archon asks for stays 24 and the oldest it accepts stays 17. With
Aether 1.2.7 it also uses two opt-in features: `subtree_update`, which
raises a steer's deadline or budget for a stage agent and its helpers in
one request, and `history_expired`, which reports expired event history by
its own code. An older aetherd serving protocol 24 still works, with one
update per helper and expired history read from the refusal's text.

The daemon protocol is 23 (was 22), for the remote-access requests:
`archon mcp` and archond must be upgraded together, and each refuses the
other's older version at hello. The store schema is 18 (was 17): the first
start upgrades a 1.4.7 store in place, so learning outlives the history
retention deletes, and adds the total of pruned spend. Archon 1.4.7 refuses a
schema 18 store, so going back needs a copy of the data directory from
before the upgrade.

**Upgrading from 1.4.7** with `archon update --yes`: the 1.4.7 updater
cannot speak protocol 23, so after the drained restart it waits out its
deadline (`--wait` plus five minutes), reports that no new archond answered
and leaves the orchestrator on 1.4.7. archond has restarted on the new
release; run `archon update --yes` again, now from the new release, to
refresh Archon's tools and renew the orchestrator. Later updates do this
themselves (see Update below).

**After upgrading**, run `archon update` and accept the restart (`--yes`
for scripts): it updates Aether to 1.2.7 and restarts both daemons, archond
and, in dedicated mode, Archon's own aetherd, then the orchestrator.
Optionally, run `archon remote setup` to switch on the mobile web app and
pair your phone ([docs/remote-setup.md](docs/remote-setup.md)).

### Mobile web app

- archond can serve a mobile web app ([docs/remote.md](docs/remote.md)):
  the queue with filters by state, repository, pipeline, priority and
  blockers; each item's stages, verdicts, summaries, cost, pull request,
  artifacts and reports; the operator chat, live; the questions and gates
  waiting on you, answered in place; enqueue, cancel, retry, pause and
  resume; and an overview of agents against caps, budgets, spend,
  repositories and pipelines. Light and dark, and it honours reduced
  motion (#312).
- It is off until you switch it on, binds loopback only (`[remote]` in
  `config.toml`), and is published over HTTPS by `tailscale serve` or your
  own proxy. A device pairs once with a one-time code (or its QR code) and
  gets its own credential, stored only as a hash and revoked at once with
  `archon remote revoke`. Each request a device sends is checked against a
  fixed list and handled as the operator CLI's; merges, promotions,
  settings and ceilings stay on the CLI (#312).
- `archon remote setup` switches it on, publishes it on your tailnet,
  checks the address and pairs your phone, explaining each step; it is
  safe to run again and takes `--yes`, `--json`, `--proxy-url`, `--local`,
  `--https-port` and `--no-pair` for scripts. `archon remote` also has
  `status`, `enable`, `disable`, `pair`, `devices`, `revoke` and `origin`.
  The installer (`ARCHON_REMOTE=1`) and the first run of `archon` offer it
  as an optional step ([docs/remote-setup.md](docs/remote-setup.md), #312).
- `make e2e` runs the app against a real archond in a headless browser:
  pairing, the queue and an item, the chat, answering a gate, enqueue,
  cancel, pause and resume, and a revoke and a disable from the CLI. CI
  runs it on the release pull request into `main` (#312).
- A failed pipeline listing in the new-item sheet and a failed page read
  in an artifact's sheet show with "Try again", as the other loads do.
- When archond closes a session (a revoke, a disable or a withdrawn
  origin), it reads until the device answers the close. Before, a frame
  it had not yet read could reset the connection, so a revoked phone saw
  a dropped connection and kept retrying instead of showing it is no
  longer paired.
- An open item no longer redraws once more when the repositories load
  after its detail, which dropped a half-read brief or a focused button
  (#316).

### Agents and messages

- A stage agent at `[limits] max_agent_messages` keeps three escalations
  and one reply to each orchestrator message, and the orchestrator is told
  once that it reached the cap (#306, #299).
- `steer --extend` and budget regrants reach the helpers a stage lead
  delegated to, not only the lead, in one request on an Aether 1.2.7 that
  serves `subtree_update` (#302, #273).
- `model_plan` choices by `tier` and `provider` are accepted by the MCP
  tools and in initiative members (#296, #300, #297).
- The event pump recovers when Aether's retention deleted events past its
  cursor; a stage whose agent finished but whose settle failed keeps the
  agent's result instead of timing out; and a retried trigger batch reaches
  a replaced orchestrator (#305, #272).

### Storage

- `archon gc` also has Aether delete the workspaces it made for the agents
  a stage delegated to, then runs `git worktree prune`; a data directory
  with mirrors in it can be removed with `rm -rf` (#308, #281).
- archond deletes the history of items settled more than `[storage]
  retention_days` ago (14 by default, `0` keeps everything), keeping
  learning, the total spend and any item still on disk or still counted.
  The SQLite WAL is cut back to 4 MiB, and the data directory is made
  readable by you alone (`0700`, database files `0600`), an existing one
  included (#308).

### Stacks

- The dependents of a dependency merged on GitHub as a squash or a rebase
  are restacked onto the landed commits instead of meeting a conflicting
  merge, and `refresh_item` no longer refuses such a branch as up to date
  (#309, #304).

### Update

- `archon update --yes` restarts the orchestrator, ends at a signal at any
  step and refuses a partial environment (#307, #271).
- When archond restarts on a release with another daemon protocol, `archon
  update --yes` takes the new archond's answer at hello as the restart done,
  instead of waiting out its deadline, and renews the orchestrator through
  the installed archon (#314).

### Doctor

- `archon doctor` and setup check that the orchestrator's engine is logged
  in and name the login step, the revival blocker names it too, and `archon
  tui` stops retrying a failed orchestrator; the release check no longer
  needs `gh` (#310, #277).

### Fixed

- A stage agent no longer inherits `ARCHON_DAEMON_DETACHED` from archond: the
  detached start now tells its daemon with a hidden `--detached-child` flag,
  so `archon daemon run` run by an agent's tests logs to the terminal as it
  does in a plain shell (#315).

### Docs

- Docs and CLI help now name `codex/gpt-6.1-terra` as the example Codex model,
  following Aether making GPT-6.1 Terra the Codex default (supersedes #303).

## 1.4.7

Released 2026-10-27.

A patch release on 1.4.6 with the fixes from the end-to-end sweep (#270):
an agent's shell no longer acts as the operator, reviewers diff against the
fork point instead of a stale local base, a reviewed `ship = local` item can
be refreshed and then merged, retries of keyed requests are idempotent, and
lessons are no longer retracted on cancels, budget caps and timeouts.

The store schema is unchanged (17), so Archon 1.4.6 still opens a 1.4.7
store. The daemon protocol is 22 (was 21), as `update_item` gained `title`:
`archon mcp` and archond must be upgraded together, and each refuses the
other's older version at hello. The Aether protocol Archon asks for stays 24;
the oldest it accepts is now 17 (was 14), Aether's own floor, so an aetherd
serving only 15 or 16 is refused at connect.

Archon 1.4.7 needs **Aether 1.2.5**, the release it is tested on and that the
installer and `archon update` install. No change in this release needs a
newer Aether. Archon checks no Aether version, so an older aetherd that
serves protocol 17 or later is not refused, but only Aether 1.2.5 is
supported with this release.

**After upgrading**, run `archon update`. It installs Aether 1.2.5 and
restarts both daemons, archond and Archon's own aetherd, through the drained
restart.

### Authority

- The `archon` CLI run from an engine's shell acts for the agent Aether's
  `AETHER_ENGINE_AGENT` and `AETHER_ENGINE_RUN` name, not as the operator:
  archond refuses it operator-only requests and lets only the orchestrator
  change Archon. Reads keep working, and an engine child that names no agent
  sends only reads (#291, [#276](https://github.com/mengsig/archon/issues/276)).
- A gate answer is refused when the operator's message negates the answer
  word ("don't approve the migration gate"), even if the cited quote leaves
  the negation out (#291).
- The orchestrator and stages no longer see Aether's native `notify`, which
  bypassed Archon's feed, push and notification center; stages also lose
  `refresh_provider_usage`. Archon's own `notify` stays (#291).

### Ship checks

- The clean check before delivery accepts a smudged LFS file whose content
  matches the committed pointer (its bytes, or its size and SHA-256), so an
  LFS repository's checkout is no longer refused as dirty. It runs no LFS
  filter; a mismatch, deletion or mode change stays dirty (#292).

### Prompts and pipelines

- Every built-in prompt, the shared proposal and report, and the stage
  contract's dependency rules diff and log against the new run variable
  `base_commit`, the branch's fork point from the local and fetched base,
  instead of the operator's local base branch, which could be far behind
  and made reviewers read upstream commits as the item's change. A refresh
  reviews from the base commit it merges. Runs saved before it fall back to
  the base's name (#284, [#275](https://github.com/mengsig/archon/issues/275)).
- code-audit: the scope lead writes a numbered `lenses.md` in which the
  brief's own lenses win over the defaults. swarm: a task may consume a path
  the fork commit already holds, and stage listings number each rerun of a
  slot (#284).

### Local shipping

- `archon merge` of a reviewed `ship = local` item lands the commit its
  newest succeeded refresh or restack fix recorded, instead of refusing a
  refreshed branch as "moved since it was reviewed". A grant still requires
  every delivery behind the landed commit to have had a review
  (#285, [#274](https://github.com/mengsig/archon/issues/274)).
- `archon queue add --onto` works in a `ship = local` repository: the new
  item works on the target item's branch, in its worktree, and ships as a
  local commit there (#285).
- A retry of an item whose proposal was approved, on the same branch and
  brief, starts past the proposal gate instead of asking again (#285).
- `update_item` (and the MCP tool) takes `title` until the item's first run
  is dispatched (#285).
- A stage that reports no change is no longer failed by Archon's own report
  pages in the worktree (#285).

### Queue and lessons

- A keyed `enqueue` retried with the same arguments is no longer refused as
  a different request when routing filled another model plan: the
  fingerprint holds the plan as asked. A key recorded by 1.4.6 holds the
  plan filled then, so it matches only a retry that fills the plan alike
  (#287, [#279](https://github.com/mengsig/archon/issues/279)).
- `queue wait` reads every item before it exits 5 and names each item
  blocked on a failed dependency, instead of stopping at the first (#287).
- `settings --set` and `--reset` start archond like other changes; a plain
  `settings` read still does not (#287).
- Lesson scoring ignores runs that judged nothing (a cancel, a budget cap, a
  timeout or an infrastructure failure), so they neither count against a
  lesson nor retract it, including the uses of such runs that 1.4.6 already
  stored as losses; `lessons stats` takes its pass rate over scored
  runs and shows how many. An activation or retraction by scoring posts a
  feed line (#288, [#280](https://github.com/mengsig/archon/issues/280)).

### Chat and TUI

- `/image` in line chat sends the attachment even where the editor cannot
  show the typed-ahead chip, a failed send keeps the images and the text,
  and leaving the chat names images never sent
  (#286, [#278](https://github.com/mengsig/archon/issues/278)).
- The TUI's `/status`, `/queue`, `/item`, `/questions`, `/repos` and
  `/lessons` are answered by archond in a note, without an orchestrator
  turn (#286).

### Notifications and CLI wording

- Cancelling items that never started posts no notification each, so a
  bulk cancel no longer floods the center; `/merge` of work already landed
  is an outcome, not a blocker
  (#289, [#282](https://github.com/mengsig/archon/issues/282)).
- Status says whether held news is due or rides along with the next
  trigger, and sums storage on one line (`--verbose` lists each directory).
  The budget blocker names the item and shows spend, cap and overrun;
  settings show budgets and caps as status does; cost names the
  orchestrator's row; model-evidence names repositories; and several
  messages read correctly ("1 minute", no stray `**` or "..") (#289).

### Docs, link workers and CI

- `docs/troubleshooting.md` has an entry for each blocker archond posts,
  with the next command, and a test fails when a new blocker is not
  documented. The guide and the orchestrator prompt say the orchestrator
  can schedule recurring work
  (#290, [#283](https://github.com/mengsig/archon/issues/283)).
- The link tests run the same supervised link workers archond runs, and a
  failed worker is restarted (#290).
- CONTRIBUTING and `ci.yml` explain why pull requests into `next` run lint
  only (#290).
- Dependencies: the GitHub Actions group, tokio 1.54.1 and rustyline 19.0.0
  (#269).

## 1.4.6

Released 2026-10-25.

A patch release on 1.4.5 for long-running fleets: stalled stages are
retried and then failed instead of waiting a day, processes a stage leaves
behind are reaped, gc no longer removes a worktree a live item uses, and
changes made through MCP can be repeated safely and followed after a
timeout.

Store migration 16 adds the `tracked_requests` table, and migration 17
indexes the refreshes 1.4.5 replaced (see Worktrees); Archon 1.4.5 refuses
the migrated store. The daemon protocol is 21 (was 19), as `refresh_item`
gained fields and `request_status` is new: `archon mcp` and archond must be
upgraded together, and each refuses the other's older version at hello. The
Aether protocol Archon asks for stays 24.

Archon 1.4.6 needs **Aether 1.2.5**, the release it is tested on and that the
installer and `archon update` install. The stage watchdog reads its
`engine_alive` and `last_event_at` agent fields, and it reaps an agent's
leftover processes itself. Archon checks no Aether version, so an older
aetherd is not refused, but only Aether 1.2.5 is supported with this release.

**After upgrading**, run `archon update`. It installs Aether 1.2.5 and
restarts both daemons, archond and Archon's own aetherd, through the drained
restart. Aether 1.2.5 migrates its own store to schema 27 on that start.

### Stage watchdog

- A stage whose agents Aether left `running` with no live engine and no
  event for `limits.stall_minutes` (default 20) is stalled; on an Aether
  that does not report `engine_alive`, silence alone over
  `limits.stall_fallback_minutes` (default 45) is. An open gate or
  question, an approval wait, a `blocked` agent or a live engine never
  stalls. A stalled stage settles as an infrastructure failure ("agent
  stalled: no engine and no events for N min"), so `limits.infra_retries`
  runs it once more on the same worktree and a second stall is final. Before,
  such a stage waited for its stage timeout, a day by default
  (#257, [#251](https://github.com/mengsig/archon/issues/251)).
- `stall_minutes = 0` turns the watchdog off.

### Process reaping (Linux)

- When a stage settles and no other stage of its run is live, archond ends
  the processes still running in the item's worktree (SIGTERM, then
  SIGKILL), such as a model server or a `nohup` job that escaped the
  engine's process group. What was ended or survived is added to the stage
  summary and the feed. Item cleanup and `archon gc` do the same before git
  removes a worktree, and keep the worktree when a process survives
  (#258, [#254](https://github.com/mengsig/archon/issues/254)).
- Only processes of the same user that an Aether engine started (they carry
  `AETHER_ENGINE_RUN` in their environment) are reaped; an operator's shell
  or editor in a worktree is never touched, nor pid 1, the archon and aether
  daemons, their ancestors or their descendants.

### MCP tools

- `refresh_item`, `retry_item`, `steer_item`, `update_item`, `cancel_item`,
  `notify`, `github_reply`, `request_merge` and `message_orchestrator` take
  an optional `idempotency_key`. For 24 h a repeat with the same key and
  arguments returns the first result and changes nothing; the key with other
  arguments is refused. Keys are kept in the store, so they hold across a
  restart (#259, [#252](https://github.com/mengsig/archon/issues/252)).
- A change archond does not answer within the 15 s budget now returns
  `pending: req_…` instead of a timeout error, and the new read-only
  `request_status` tool reports whether it was applied, failed, is still
  pending, or was interrupted by a restart, with its result. It is answered
  while archond is in standby too. When archond cannot record a change's
  outcome, the call fails and says whether the change itself was applied.
  `request_status` reports the outcome from memory until a later prune pass
  records it. While 128 such requests are held, running or unrecorded, a new
  change is refused before it runs (#259).
- `refresh_item` takes optional `model_plan`, `model_reasons` and
  `stage_timeouts`, checked as in `enqueue`. Without them a refresh runs on
  the stage defaults instead of copying the finished item's plan
  (#261, [#255](https://github.com/mengsig/archon/issues/255)).

### Orchestration

- Pull request checks GitHub never started (billing, no runner) are a quiet
  `pr_checks` feed line first, and wake the orchestrator once only if they
  are still unstarted 30 minutes later; under `checks = "waived"` they stay
  a quiet line. A pull request with no checks is a quiet line too (#261).
- A delegated agent's effort shows in `get_item`'s cost split while its
  stage still runs, instead of "effort unknown" (#261).
- An agent of a running stage that leaves an inbox item unread past
  `[dispatcher] inbox_unread_after` (15 minutes by default) shows as a stage
  health warning in `get_item` and `status`, the sign of a lead that died
  while its children finished (#261).

### Daemon

- The read tools the orchestrator polls (`list_queue`, `get_item`,
  `get_stage`, `list_repos`, `queue_status`) read on read-only connections
  of their own, so they no longer wait behind a write: with a write held for 3 s, `list_queue`
  answered in 6 ms instead of 3 s. Each read holds one snapshot of the
  store, so its parts agree with each other. WAL checkpoints run every 2 s on
  their own connection, off the writer's lock (#259).

### Worktrees

- gc: a worktree is kept while any non-terminal item uses it, not only
  while the item whose run left it is live. A refresh or restack fix works
  in its owner's worktree, so a pass that collected an earlier, settled
  refresh of an item removed the worktree a later refresh of it was
  running in. A pass now decides by path: it ages a worktree by the latest
  run any of its items had there, leaves out every place a queued,
  dispatching, running or blocked item or a live run uses, and marks the
  worktree's owner too, so dispatch holds a refresh queued meanwhile until
  the pass is done. `archond`'s removal after shipping asks the same. A
  refresh that replaced an earlier one for the same base commit still
  counts that one's runs, so retrying it does not let gc remove the
  worktree it just used. Store migration 17 does the same for a refresh
  that 1.4.5 replaced (#260, [#256](https://github.com/mengsig/archon/issues/256)).
- A stage whose workspace is gone fails with `workspace missing: <path>`,
  its engine's error after it, instead of only that error (such as an engine
  "not installed"), and is not retried as an infrastructure failure there.
  A retry adds the worktree again from the item's kept branch (#260).

## 1.4.5

Released 2026-10-24.

A patch release on 1.4.4, with no store migration and the same daemon
protocol (19). The stack parent's new `closed` mark is a defaulted field in
the stack row's JSON, so older rows read as before.

Archon 1.4.5 needs **Aether 1.2.4**, the release it is tested on and that the
installer and `archon update` install. Archon still asks Aether for protocol
24 and checks no Aether version, so an older aetherd is not refused, but only
Aether 1.2.4 is supported with this release.

**After upgrading**, run `archon update`. It installs Aether 1.2.4 and
restarts both daemons, archond and Archon's own aetherd, through the drained
restart.

### Stacks

- restack: a stack parent whose pull request closed without merging no
  longer pins its child. Before, it stayed "unmerged" forever, so every
  restack pass moved the child's pull request back onto the dead branch with
  `gh pr edit --base`, undoing a manual retarget, and merged that branch into
  the child again. The parent is now marked closed when its pull request
  settles unmerged; the base, the fork, restack merges, the delivery proof,
  the operator merge and refresh skip it, so the child falls back to the next
  open parent or the repository base and stays there. A reopened pull
  request does not make the parent open again (#244).

### Agents tree

- Stage agents under a run node are named by their stage alone
  (`implement`, `review 2/3`, `ship`), with attempt and retry notes only
  above one, because the run node's row already names the item and its
  title. Agents created before the upgrade keep their names. Aether 1.2.4
  shows such a passive run node as a group header with the subtree's status
  and cost (#247, #248).

## 1.4.4

Released 2026-10-23.

A hotfix release on 1.4.3, with no store migration and the same daemon
protocol (19). Archon 1.4.4 still needs **Aether 1.2.3**. Anyone who removes
repositories should upgrade: `archon update` restarts archond on the fix.

- daemon: archond no longer hangs when it watches the checks of a delivered
  pull request whose repository was since removed (`archon repo remove`).
  Ending that watch took the store's lock while the lookup that found the
  repository missing still held it, so archond deadlocked at its next
  maintenance pass: every `archon` command, the TUI and the `archon` MCP
  tools waited forever, and a restart hung again within minutes because the
  watch was never deleted. The watch now ends quietly, as intended. An
  archond already hung does not answer `archon update`: stop it with
  `kill $(cat $XDG_RUNTIME_DIR/archon/archond.pid)`, install 1.4.4 and start
  it, and it clears the watch. Agents running in Aether are picked up again.

## 1.4.3

Released 2026-10-22.

A patch release on 1.4.2, with no store migration. The daemon protocol is now
19 (`archon gc --preview`, #234; a 1.4.2 archond would ignore the preview and
collect for real). archond and `archon` must speak the same protocol, so a
1.4.2 archond refuses a 1.4.3 client until it is restarted.

Archon 1.4.3 needs **Aether 1.2.3**, the release it is tested on and that the
installer and `archon update` install. Archon still asks Aether for protocol
24 and checks no Aether version, so an older aetherd is not refused, but only
Aether 1.2.3 is supported with this release.

**After upgrading**, run `archon update`. It installs Aether 1.2.3 and
restarts both daemons, archond and Archon's own aetherd, through the drained
restart, so the new protocol, settings and watchers take effect.

New settings, all in `config.toml`:

- `[limits] max_load_per_cpu` and `[limits] min_available_memory_gb`, both
  off unless you set them (#72).
- `[review] auto_repair`, on by default (#237).

### Review gate

- A reviewer's result is also read from one fenced JSON block or a final
  `VERDICT: PASS|FAIL` line with `head:`/`base:` lines; prose without a
  verdict is refused with what to send instead, and a fenced verdict that
  contradicts the final line is refused. A reviewer id the lead mistyped is
  resolved to the one lead child it resembles, else to the lead's completed
  reviewers with a verdict, and coverage is checked as before; a refusal
  lists the lead's reviewer ids. The stage record keeps each reviewer's
  verdict, head, base and finding count, shown by `archon show` (#237).
- When a lead's review-fix loop has had four commits failed by a reviewer,
  archond posts one blocker notification with the item, the round count and
  the latest finding titles, and the run goes on. Three parallel reviewers
  of one commit are one round; the count restarts with each stage attempt
  (#237).
- A run that fails only because the gate refused its review or ship record
  is retried once, automatically, in the same worktree and branch, with a
  note that quotes the refusal and asks for the record to be repaired. The
  feed says so and the failed run stays in the item's history; a second
  refusal fails the item with both reasons. Cancelled and steered runs and
  every other failure are untouched. `[review] auto_repair = false` turns it
  off (#237).
- Under an item budget, a reviewer that cannot report its cost is refused
  when the item is queued, and a combined autonomy and budget update is
  checked against the review it leaves (#191).

### Merge, stacks and queue

- A merge request no longer fails while GitHub is still computing whether
  the pull request can merge. It waits, reading again with a 5-60 s pause
  for up to 60 minutes from when the wait began; it merges once GitHub says
  it can, refuses on a conflict, a moved head or the timeout, and never asks
  the operator again for the same pull request at the same head (#241).
- A stacked item can be merged and diffed after its parent merged; a pull
  request still aimed at the merged parent is retargeted onto the base, and
  the not-merged error names the parent to merge first. Steer on a cancelled
  item is refused and points at retry (#225).
- Restack first fast-forwards the branch to its pull request's head, so
  commits made outside Archon are kept, and records parents the branch
  already contains. A push the remote refuses as not a fast-forward is told
  to the operator once per pull request head and not retried until the
  parent moves, instead of looping (#203).

### Host resources and gc

- Dispatch holds new work while the host is too busy: past
  `[limits] max_load_per_cpu` (1-minute load per CPU) or below
  `[limits] min_available_memory_gb` (`MemAvailable`), no item and no stage
  agent starts until load is below 90% of its limit and memory 10% above;
  running agents finish. `archon status` and each waiting item show the
  measured values and the next step. Both are off by default (#72).
- `archon gc --preview` lists the worktrees gc would remove and the build
  output it would delete, and deletes nothing. With `[worktrees] cache_dirs`
  unset, gc now deletes only known build output (`target`, `node_modules`,
  `.venv`, `__pycache__`, `dist` and similar) and keeps other ignored files
  such as `.env` (#72, #226).
- Archon's own `.archon/reports/` pages and `.archon/swarm-plan.json` no
  longer make a worktree count as dirty, so gc removes it as it should;
  `.archon/config.toml` and pipelines still count (#226).
- The "mixed locations" guard no longer blocks archond from starting (after
  a crash, for instance) when private XDG config and data directories sit
  beside an `ARCHON_SOCKET`; `archon doctor` uses the same check (#226).

### Orchestrator and feed

- archond tells the operator, and nudges the orchestrator to continue, when
  it has had a turn open for 30 minutes with no message, tool result or
  usage update (a hung model request). At most three nudges per
  orchestrator; an archond restart into an open turn still watches it
  (#223).
- A batch of operator messages queued while the orchestrator was busy gets
  one reply that names them all, so none is left without an answer; the log
  labels the orchestrator by its `--kind` name (#227).

### Pipelines

- Swarm: the planner's `.archon/swarm-plan.json` stays an uncommitted file
  in the run worktree, hidden through `info/exclude`, so no shipped history
  carries it (archond refuses a plan the planner committed or staged, or
  that appears anywhere in the history). Archon deletes each role's local
  branch once its merge is recorded and again before the run is marked
  finished. Role branches are never pushed (#195).

### CLI and docs

- A malformed item id reads "'x' is not a valid item id" with the expected
  format and `archon queue list` to find ids. The autonomy ceiling refusal
  and `archon status` say which values the ceiling allows and how to raise
  it. `archon queue add --help` and the docs show the `provider/model`
  model plan format (#228).

## 1.4.2

Released 2026-10-22.

A patch release on 1.4.1, with no store migration. The daemon protocol stays
18, but `archon merge` and `archon diff` use requests a 1.4.1 archond does not
know, so restart archond after upgrading (`archon update` does).

Archon 1.4.2 is released with **Aether 1.2.2**, which the installer and
`archon update` install. Archon still asks Aether for protocol 24, so an older
aetherd that serves it runs everything as before; the `archon tui` welcome
block needs Aether 1.2.2, and image paste and notifications need 1.2.1 or
newer, as in 1.4.1. Archon starts Aether with `AETHER_MANAGED_BY=archon`, so
Aether 1.2.2's own update offer at launch stays off there and `archon update`
updates both.

**After upgrading**, run `archon clear-notifications --all` once. Older
versions left blocker and outcome notifications open that nothing resolves
now; new ones resolve themselves.

### Update and first run

- `archon update` is one command: after it installs the release it asks
  (`--yes` answers, `--no-restart` declines), updates Aether, restarts
  archond and Archon's own aetherd through the drained restart, and
  restarts the orchestrator. Your own aetherd is never restarted
  ([docs/install.md](docs/install.md#updating), #188).
- Every `archon`, `archon tui` and `archon chat` on a terminal checks for a
  newer Archon or Aether and offers the update, with a per-version skip,
  `[update] check_on_launch = false` and `ARCHON_NO_UPDATE_CHECK=1` to opt
  out. It never waits more than 1.5 s, stays silent offline and caches its
  answer for `[update] cache_for`. Reminder idea from #187 by @Markfds01.
- Update suggestions (#208): `archon status` ends with `run archon update`
  when a checked latest release is newer; the launch prompt links the
  release notes and says that running agents are waited for and what
  restarts; `/update` (terminal UI menu, `archon chat`, Aether chat) is
  `/upgrade both latest`; a declined first-run offer to register a checkout
  is remembered per directory and not asked again.
- A bare `archon` on a new machine offers the first-run setup, `--help`
  groups its commands, and the README's quick start is one command (#205).
- `archon tui` shows an Archon welcome block (repositories, queue counts, an
  example request) with Aether 1.2.2, and gains `/repos` and `/lessons`
  (#210).

### Local ship

- A ship = local result can be reviewed and landed: `archon diff` and `/diff`
  show its branch, repository and diffstat, and `archon merge` fast-forwards
  the base to the reviewed commit through the same confirmation as a pull
  request. It refuses, changing nothing, when the base moved, the history is
  unrelated or the checked-out base has local changes, and never forces
  (#206).

### Notifications and attention

- Notification center: an item's blockers (such as a stage's escalation) are
  resolved when the item is steered, one of its questions is answered, or it
  finishes, so "waiting" no longer counts what was acted on. A succeeded item
  whose summary says `BLOCKED:` is an outcome, not a blocker. New
  `archon clear-notifications <item>|--all` and the orchestrator's
  `clear_notifications` tool resolve the rest (#194).
- Outcome notifications resolve when a settled item is viewed, so finished
  items no longer stay unread; `archon status` and `/status` list proposed
  lessons with the commands to accept or retract them. A work stage that
  needs no change can say why instead of shipping, and the run succeeds only
  after archond proves the branch has no commit beyond its base and a clean
  worktree (#207).
- Chat paste says why when the clipboard offers an image that could not be
  read or is of an unsupported type, instead of leaving the line unchanged;
  ids made in a row now sort in the order made, so same-millisecond feed
  notes and steer deliveries keep their order (#194).

### Stability

- archond no longer stops on stored or external state. Every
  background task is supervised and restarted with a growing pause (switched
  off with a notice after repeated failures); a corrupt run variable, a bad
  pipeline file, malformed `gh` output or an unknown Aether event fails or
  skips only the record it belongs to, which `archon doctor` and
  `archon status` list as quarantined with the exact retry and cancel
  commands.
- archond no longer panics on every start for a done initiative whose member
  was re-run (#200). Follow-ups: an initiative that was done or failed
  re-opens when one of its members is retried (a cancelled one is retried
  with `archon initiatives retry`); maintenance of one initiative that hits
  a bug no longer stops the daemon or the other initiatives; a crash of
  archond leaves a marker that the next start logs, shows in `archon status`
  and `archon doctor`, and posts once to the operator chat; an `archon mcp`
  bridge older than its daemon restarts itself once Archon was upgraded, and
  `/upgrade` refreshes it; the question of a decided or withdrawn gate is
  closed with the gate.
- Archon's own aetherd taking longer than 10 s to answer at startup (its
  recovery of a big data directory) no longer fails the start with "the
  daemon did not answer ... it is still running". Archon waits while the
  aetherd's startup log keeps growing, and gives up only after two quiet
  minutes or 30 minutes in all.
- The ship stage no longer panics with "one URL" on git older than 2.46
  (#185, by @Markfds01 in #186).

### Runs, review and pipelines

- A run stops at dispatch when the repository's git identity no longer
  matches the recorded one, instead of being refused at ship after its work;
  the refusal on retry says how to fix it (#190).
- A review that no budgeted reviewer can run is refused before any work, and
  under a budget Archon picks reviewers that report their cost (#191).
- The orchestrator reads a repository's state before stating facts about it,
  and looks again for a mirror still being made (#192).
- Clearer refusals and hints from `repo add`, `queue refresh` and gates;
  `--stage-timeout` on `queue add`, `steer` and `retry`, and `stage_timeouts`
  on the `retry_item` tool (#193).
- `archon say` waits while aetherd restarts and names the next command;
  clearer id, unknown-command and `archon doctor` wording (#209).
- The swarm pipeline keeps worker caches and its plan out of the shipped
  diff, documents that it needs two agents, and a lesson with a colon is no
  longer dropped (#195).

### Dependencies

- CI's `taiki-e/install-action` 2.87.29.

## 1.4.1

Released 2026-10-20.

A small patch release on 1.4.0, with no store migration. The daemon protocol
is now 18 (it was 17), so `archon` and archond upgrade together.

Archon still asks Aether for protocol 24. Image paste and the notification
center need **Aether 1.2.1** or newer: it serves image attachments and the
`notifications` feature, and both were tested with it. Against an older
aetherd, such as 1.2.0, archond logs one line and posts no notifications;
everything else here works on every aetherd 1.4.0 worked with.

Images reach the orchestrator from `archon chat`. Ctrl+V (or Alt+V) attaches
a copied image as a chip, `[image #1]`, read through `wl-paste` or `xclip`;
with only text on the clipboard it pastes the text, and Ctrl+Shift+V stays
the terminal's plain-text paste. A copied or typed path to an image file,
`/image <path>` and `archon say --image <path>` attach files, and Backspace
after a chip removes its image. archond checks each message as Aether does
(at most 10 PNG, JPEG, GIF or WebP images, 3.8 MB each, 10 MB together),
delivers the images through Aether's `send_message` attachments (an aetherd
speaking protocol 19 or later), and keeps only `[image: name, size]` in the
feed. A text-only message is the frame it always was.

Steering several running items at once, or one item several times, no longer
panics archond ("steps are only added while one is made"). A steer's delivery
to a stage run and the sweep's could both make the same owed steps and then
both forget them; deliveries to one stage run now take turns, so each steer
is delivered exactly once.

A reviewer's verdict is accepted in any letter case: `PASS`, `Pass` and
` fail ` count as `pass` and `fail`, as do the same words in `review.verdict`.
Any other word is still refused.

Against an aetherd with a notification center (feature `notifications`),
archond posts every open operator question there, gates included, with its
suggested answers as actions, and posts blockers and outcomes without. An
answer given there is applied as `/answer N <choice>` is, under the same
rules, and a question closed anywhere else resolves its notification. An
older aetherd is left alone: one log line, no change.

Every pull request Archon opens or updates now carries one risk label,
`risk: low`, `risk: medium` or `risk: high`, and a "Risk" section at the
top of its body saying what the level means for merging, why it was chosen
and the evidence: the files and areas touched, the diff's size, the checks
run, the review and any screenshots. The implementing agent proposes the
level by a written rubric, a reviewer confirms or changes it, and archond
applies it at every delivery, creating the three labels where the
repository lacks them. `get_item`, `list_queue`, `queue list` and
`queue show` show the level. The label is advisory only: no merge, gate or
review rule follows from it, and a label GitHub refuses never fails a
delivery.

Dependencies: `serde_json` 1.0.154 and `tokio` 1.53.3, both patch releases,
and CI's `taiki-e/install-action` 2.87.28.

## 1.4.0

Released 2026-10-19.

Operator commands are easier to use and safer to grant: `/archon answer`,
`approve`, `reject` and `merge` work as whole-message commands, a host
command's applied or refused result shows in the TUI without an orchestrator
turn, and a GitHub operator's commands reach only the repository of their
thread. archond now supervises its own aetherd and restarts one that was
killed. 1.4.0 holds every 1.3.2 fix, so it upgrades 1.3.1 and 1.3.2 alike:
no store migration, daemon protocol 17 as before.

Archon asks Aether for protocol 24 and needs **Aether 1.2.0** for the whole
TUI experience. With an older aetherd it falls back to the newest protocol
that aetherd serves, down to 14: Aether 1.1.x (protocol 23) shows host
command results as notes led by `Applied:` or `Refused:` instead of coloured
by level, and an Aether before 1.1.0 has no notes, so archond logs one
start-up warning and the results stay in Archon's feed only.

### Added

- `/archon answer N …`, `/archon approve`, `/archon reject` and `/archon merge
  ITEM` work as `/answer`, `/approve`, `/reject` and `/merge`, with the same
  sender checks and results; the `/archon` usage error lists them (#109).
- archond adds a display-only note to the orchestrator's transcript when it
  applies or refuses `/answer`, `/approve`, `/reject`, `/merge`, `/upgrade`,
  `/watch` or `/archon`, so the TUI shows the result at once; protocol 24
  notes carry an applied or refused level (#141, #153, #155).
- `/approve` and `/reject` take a note; out-of-range option numbers and a
  malformed `q_` reference are refused (#142, #143, #150).
- The line chat handles `/upgrade` and `/watch` and lists them in `/help`
  (#146, #154).

### Daemon

- archond supervises its own aetherd in dedicated mode: when nothing listens
  on its socket for two seconds it starts aetherd through the CLI's lifecycle
  and start lock and says so in the feed. A failed start backs off from 10 s
  to 5 min, is posted as a blocker once per outage, and `archon status` names
  the failure and `archon daemon start`, which retries at once. An aetherd
  that listens but refuses the handshake is reported as refused. Shared mode
  is unchanged (#119, #171).
- `archon daemon restart` and `upgrade` load `config.toml` first and refuse
  with the parse error while archond keeps running; `daemon stop` refuses
  while runs are active, naming how many, unless given `--force` (#118, #159).
- Status and doctor compare the configured orchestrator model and effort with
  the running generation and report `configured X, running Y` as stale (#121,
  #160).

### Security and authority

- The orchestrator's repository mirrors are read-only on disk: archond
  clears every write bit of a mirror's work tree after each refresh, so the
  orchestrator's own edit, patch or shell write into `repos/<name>` fails
  on Codex and Claude Code alike, where the prompt alone did not hold. A
  change made anyway (after a `chmod`, or a commit through git) is undone
  at the end of the orchestrator's turn, posted to the feed and sent to
  the orchestrator as a waking `mirror` event (`reverted`). Remove a mirror
  by hand with `chmod -R u+w` first.
- A GitHub operator's commands are scoped to the repository of their thread:
  settings, merges, approvals and item changes of other repositories, and
  global settings, caps, pause and resume, are refused. A loosening change in
  the thread's own repository asks for confirmation (#135).
- `request_authority` needs a meaningful quote on word boundaries (3 words or
  12 non-space characters unless it is the whole message), and a gate
  answer's quote must contain the answer word (#140).
- In shared mode every operator chat command is refused visibly, in the feed,
  as a TUI note and as an unapplied trigger (#145, #156).
- Hardening: artifacts are copied through `O_NOFOLLOW` handles and symlinked
  files or directories are refused; an existing socket directory is
  tightened to 0700 (another user's writable one is refused) and sockets bind
  under umask 0077; fast checks drop `GIT_*` like full checks; `publish_report`
  refuses paths outside a registered repository or item workspace; `wget`
  runs with `--https-only` (#124, #157).
- The daemon's git disables `commit.gpgSign`, `tag.gpgSign` and
  `gpg.program`, so team merges neither need a signing key nor run a
  repository's `gpg.program` (#116, #139).
- Request authority is classified exhaustively, so a new request kind does
  not compile until it is classified; the authorization steps of the request
  handler are named and their order is tested. No request gains or loses
  authority (#130, #134, #169).

### Merge paths

- Items delivered onto another pull request are refused by `request_merge`,
  `merge=auto` and `MergeItem`, naming the pull request to merge by hand; the
  owed auto-merge is pinned to the delivered commit (#137).
- A pending merge confirmation closes when the pull request's head moves
  (#138, #161).
- Merges and refreshes read a run's retained base through one helper, so
  items forked from a non-configured base still merge after a prune (#117,
  #149).
- `repo add` records the checked-out branch when no base is given and
  refuses an empty repository, a detached HEAD, and a `ship = pr` repository
  without an `origin` remote (#136).

### Fixes

- A Codex reviewer that writes its `complete_task` call out as its final
  text (`{"summary": …, "structured": {verdict…}}`) has that verdict read,
  instead of failing the stage and costing a retry.
- Every orchestrator reply is kept when a second operator message arrives
  mid-turn (#144, #152).
- Saved caps survive restarts and their lifetime is documented; zero means
  unlimited everywhere, and disabled budgets are warned about (#151).
- `pipelines check` rejects empty prompts, `lessons stats` works after a
  repository with runs is removed, and titles refuse control and bidi
  characters (#122, #123, #125, #162).
- The CLI exits quietly on a closed pipe, validates pause, resume and id
  arguments, rounds costs consistently and labels time zones (#126, #128,
  #129, #168).
- GitHub reply marker stripping is idempotent, feed settings lines are
  sentences, and operator usage and confirmation wording is fixed (#127,
  #147, #148, #170).
- Dead code is removed, the longest non-authority functions are split, and
  archon-daemon's integration tests build as one binary (#131, #133, #172,
  #173).

### Docs

- The reference docs match the code, with consistency tests that hold them
  to it, and cover the autonomy keys and chat history (#132, #166).

## 1.3.2

Released 2026-10-19.

### Fixes

- `refresh_item` on an item queued `onto` a pull request merges that pull
  request's current head, not the repository base. When another delivery moved
  the head, so the item failed at ship, a refresh now keeps its run, review and
  history, and it delivers as a fast-forward of the pull request. The ship
  failure tells you to refresh the item instead of queueing new work (#111).
- An item queued `onto` a pull request now counts a review that read from the
  pull request's frozen head as a review of the whole change. The review gate
  used to start the change at the pull request's fork from its base, so such a
  review failed as "read only from" an unanchored commit (#110).
- A timed-out stage's gate message now reports how long the stage actually ran,
  rather than the pipeline's default timeout (#165).
- A swarm plan that Archon refuses (an objective over 8000 bytes, more tasks
  than the agent caps run at once, an interface written as a string) goes back
  to the planner in the same stage with every problem listed, at most twice,
  before the stage fails. The planner's brief now states the run's task limit,
  the byte limits and the exact plan shape up front (#167).

## 1.3.1

Released 2026-10-18.

Archon ships a builtin `swarm` pipeline for changes that split into
independent parts. A plan stage divides the change into tasks, each with its
own disjoint owned paths. Build workers then run in parallel, one per task,
and can mix engines: the model plan's `build` list is taken one entry per
worker in task order, so a `codex` worker can sit beside Aether ones. An
integrate stage merges the workers' results, runs the checks and reviews the
whole change. Peers message each other through Aether 1.1.1 when it is
available.

Try it:

```sh
archon queue add --title 'Add the export command' --pipeline swarm \
  --brief-file brief.md --model-plan-file plan.json
```

```json
{"plan": [{"tier": "strong"}],
 "build": [{"tier": "fast"}, {"tier": "fast", "provider": "codex"}],
 "integrate": [{"tier": "strong"}]}
```

See `docs/PIPELINES.md` for the plan format. Watch a run with `archon queue
show <id>`.

## 1.3.0

Released 2026-10-17.

Repositories can work in tiers: items fork from an integration branch and run
a fast check limited to what they change, archond verifies the integration
branch in the background, bisects a red run to the merge that broke it and
queues one fix, and `archon promote` moves a fully green integration branch
into the release branch and runs a confirmed release hook. Work can be queued
`onto` an existing pull request and is delivered into it with a fast-forward
push. Pull requests are tracked by number, a repository can run `gh` and its
pushes as its own GitHub user and refuse attribution lines, and `archon
release check` gates publishing. Tier-only stages are routed across providers
by weight and live quota headroom, and push notifications reach the operator.
The store migrates automatically on first start (migration 15); older Archon
binaries refuse the migrated store. Daemon protocol 16.

### Added

- Verification tiers per repository: `integration_branch`, `release_branch`
  (default `main`) and `[checks] fast` / `full`, read from a committed
  `.archon/repo.toml` or set with `archon repo set --integration-branch`,
  `--release-branch`, `--fast-check` and `--full-check` (registry values win
  field by field; any change needs the operator). New items fork from
  `origin`'s freshly fetched integration branch and their pull requests target
  it; a missing integration branch is created from the release branch. Every
  stage contract names the fast command and forbids the full suite.
  Repositories without tiers behave as before (#84).
- Affected-only fast checks: the fast check may name `{packages}` or
  `{packages:<flag>}`, filled with the Cargo workspace crates a change touches
  and their dependents (elsewhere, the top-level directories it changes).
  Before delivery archond runs the trusted check again on the committed tree,
  one at a time per host with a 30 minute limit, and refuses the item with the
  output's tail when it fails. Only the registry's command runs, or a
  committed `.archon/repo.toml` command the operator confirmed word for word
  with `archon repo set --confirm-fast-check` (#89).
- Integration branch verification: a new archond worker verifies each
  integration branch's head after a batch of merges or once it is idle, from
  the commit's GitHub check runs when CI covers it, else by running
  `checks.full` in a sealed daemon-owned checkout under one build slot per
  host. A red head is bisected over the first-parent merges since the last
  green commit, one fix item naming the culprit is queued onto the integration
  branch, and the operator is notified. `status` and `queue_status` show each
  branch's health, last green commit and the merges since. A committed full
  check runs only once confirmed with `archon repo set --confirm-full-check`
  (#88).
- Promotion: `archon promote <repo>` and the `promote` tool merge the
  integration branch into the release branch with a merge commit once the
  full check is green on its exact head, then fast-forward the integration
  branch. A red, verifying, unverified or moved branch is refused with the
  reason; an orchestrator without `grant_merge` stops at the open pull
  request. An optional release hook (`archon repo set --release-hook`, or
  `[checks] release` confirmed with `archon repo set --confirm-release-check`)
  runs at the merge commit. A promotion a merge queue held is finished by
  promoting again once it landed (#90).
- `onto` work for an existing pull request: `enqueue`, `queue add --onto` and
  initiative members take `onto: {item | pr | branch}`. archond freezes the
  pull request's identity, head and base at enqueue and refuses closed, merged
  or fork pull requests, ones the operator cannot push to, local-ship
  repositories and `onto` with dependencies (#96). Delivery pushes the
  reviewed commit onto the pull request's head branch as a leased
  fast-forward, never forced, to a destination proved to be the head
  repository, and confirms the new head; the run ends `SHIPPED: updated #<n>
  to <sha>`. The pull request's title, body and base are left alone, and
  stacking on or refreshing a delivered `onto` item is refused (#97).
- Per-repository GitHub user: `archon repo set NAME --gh-user LOGIN`
  (operator only; `--gh-user ""` clears it) runs that repository's `gh` calls
  and pushes with the login's token from `gh auth token`, given only to that
  call and never logged or stored. A login without a token or a non-github.com
  origin is BLOCKED, with no fallback to the daemon's account. `archon doctor`
  checks each login. Fetches and the GitHub watcher keep the daemon's login
  (#85).
- Attribution policy: `archon repo set --attribution` (or `/archon set --repo
  R attribution=...`) takes `item-id` (the default) or `none`. Under `none`
  the PR body has no `Archon item:` line and delivery refuses a PR body or
  commit carrying a `Generated with` footer or `Co-Authored-By:` trailer,
  quoting each line (#75).
- `archon release check [owner/repo]` audits release health: version tags,
  each platform's archive and `.sha256`, `SHA256SUMS`, `VERSION`, the highest
  stable version as Latest and whether the latest completed CI run got a
  runner; `--json` is supported and `archon doctor` runs it for Archon and
  Aether. The release workflow runs it with `--pending-tag` and `--assets`
  before creating the draft, so a broken release history blocks publishing
  (#92).
- Provider routing for tier-only stages: `[models] provider_weights` (with a
  per-repository overlay and `default_provider_weight`) picks one provider per
  item by a deterministic weighted draw, kept while it meets each stage's
  capability floor; `get_item` shows the routed provider, and `archon cost
  --by provider` and `model_evidence` report each provider's share (#78). The
  weight is scaled by the live quota headroom Aether reports; `[models]
  reserve_percent` and `interactive_providers` keep part of each window back.
  An item out of headroom moves to another provider (recorded as
  `provider_switch`), and when every provider is out it is held until the
  earliest reset. `status` and `queue_status` show each provider's
  headroom, reserve and next reset (#80).
- Push notifications: a `[notify]` section sends gate, question, failure,
  blocked, pr_checks and budget events through a command (such as `ntfy`) or
  a webhook, rate-limited by `min_gap_secs`. Events carry only an id, the item
  title and a line Archon writes (#93).
- Default reviewers: reviewers with no `<stage>.review` plan use the
  `[review]` profile (`default_tier = "balanced"`, `default_effort = "low"`,
  `prefer_other_provider = true` by default), resolved from the catalog at
  spawn under model policy (#95).
- Every new orchestrator generation first receives an `orchestrator_briefing`
  built by the daemon from its store: unfinished items, recent outcomes, open
  questions and gates, initiatives and recent chat (#76).
- Orchestrator freshness: `archon status`, `archon orchestrator status`,
  `queue_status` and a new `doctor` check show the generation and whether its
  prompt, tools or lessons are outdated, so an owed restart is visible (#87).
- `archon autonomy` and the `autonomy_policy` tool list every structural
  limit with its value, default, ceiling and source, and the directives in
  force as n/20; a refused directive names the oldest and soonest-to-lapse
  ones to clear (#94).
- `operator_answer` triggers carry the question they answer, labelled with its
  number, so a delayed answer stays understandable (#79).
- `archon tui` puts Archon's operator commands (`/answer`, `/approve`,
  `/reject`, `/merge`, `/archon`, `/status` and the rest) in the Aether TUI's
  `/` menu, through `aether tui --host-commands`, in dedicated mode
  (`/pause` and `/resume` stay Aether's own there). An Aether
  without that option prints a warning and starts without them (#102).
- Under `grant_merge`, a reviewed request with pending checks waits for them
  and then merges without asking; a failed check or a 60-minute wait asks the
  operator. A new operator-only repository setting `merge_waive_checks` (for
  example `["next"]`) lets reviewed pull requests into those base branches
  merge under `grant_merge` without waiting for checks (#103). See
  `docs/configuration.md` and `docs/operator-authority.md`.

### Changed

- Pull requests are tracked by number and repository instead of branch name,
  in a new `run_pull_requests` table; settled state is keyed
  `pr_settled:<host>/<owner>/<name>#<number>`. Restack and refresh act only on
  the run's own pull request (#81).
- archond serves hello, reads and status (with a `recovery` progress section)
  while recovery runs; a change waits up to 2 s for recovery and is then
  refused with a typed `recovering` error to retry (#83).
- The orchestrator prompt carries its 3.6 KB GitHub section only when the
  watcher is wanted (#91).
- CI runs on pushes to `main` and `next`; pull requests into `next` run only
  lint, those into `main` the full suite; runners are pinned to
  `ubuntu-24.04` (#64, #86).
- `/a` is gone: answer with `/answer N …`. archon chat and archond reply to
  `/a` with "use /answer", and every hint that offered `/a` names `/answer`
  (#102).

### Fixes

- `queue_status` answers from a bounded local snapshot: Aether's sections and
  the disk probes share one deadline and stale sections are named with their
  age, so a slow aetherd or filesystem no longer stalls status. The waiting
  list is paged (50 by default, 500 at most) (#77).
- A repository whose open pull requests cannot be listed is asked once per
  observation pass, with one coalesced warning (#74).
- Default reviewers: `[review] default_tier` is a preference. Under a model policy
  that permits nothing at the tier, the reviewer rule names the best permitted
  model (or the lead's own) instead of sending the agent to `list_models`, which
  ended in cancelled delegations (#101).

### Upgrading

The store migrates to schema 15, which adds `run_pull_requests` and converts
each run's verified pull request URL into a number-based identity; legacy
branch-keyed settled entries are rekeyed when the branch maps to exactly one
pull request, and the rest are asked again. The migration is one-way: a 1.2.5
`archond` refuses the migrated store. Back up `archon.db` first, and stop the
1.2.5 `archond` before updating the binary with `archon update`, since the
daemon protocol is now 16; see
"Back up before a release that migrates the store" in
[docs/install.md](docs/install.md).

## 1.2.5

Released 2026-10-16.

Review-holding leads now get reviewer-model advice based on the repository's
policy when they spawn, and recovery of running work no longer depends on
reading repository configuration. Local release builds can now produce the
tagged archives and checksums without GitHub Actions. Daemon protocol remains
13, and no store migrations changed.

### Added

- `scripts/build-release-local.sh <tag> <outdir>` builds release archives,
  `SHA256SUMS` and `VERSION` from a tag without GitHub Actions. Darwin targets
  need `SDKROOT` pointing at an Apple SDK; see [development](docs/development.md)
  (#62).

### Fixes

- A review-holding lead's reviewer-model advice follows the model policy as it
  stands when the lead spawns, so narrowing a repository's policy mid-run
  reaches later leads. Recovering a running item no longer reads the
  repository's config, so a malformed one no longer fails work that was
  already running (#61).

## 1.2.4

Released 2026-10-15.

Model plans speak in tiers: with Aether 1.0.9 a stage can ask for `fast`,
`balanced`, `strong` or `frontier` and Archon resolves the model from Aether's
catalog within model policy. Operators approve gates and change safeguards
from chat, the TUI or GitHub; ask for a merge in chat and it lands on current
main; new branches fork from a freshly fetched base and `refresh_item` brings a
stale pull request up to date. Upgrades drain first, builds are lean and per
item, and logs, reports and artifacts expire. Codex work stays priced after
Aether's subscription estimates. The store migrates automatically on first
start (migrations 13 and 14); older Archon binaries refuse the migrated store.
Daemon protocol 13.

### Added

- Tier-based `model_plan`: an entry may be `{tier, effort, provider?}`
  instead of `{model, effort}`, with tiers `fast`, `balanced`, `strong` and
  `frontier` (`strongest` is an alias of `strong`). Archon resolves them from
  Aether's `list_models` tiers within model policy at enqueue, update, retry
  and dispatch, prefers the orchestrator's provider unless one is named, falls
  back downward and records the fallback. get_item and the CLI show the tier
  and the resolved model. Defaults resolve the pipeline nudge's tier, capped
  by `[models] max_default_tier` (default `strong`; a repository may only
  lower it). Exact pins and stored plans behave as before (#59).
- Operator authority from every channel: proposal and report gates, and the
  supported safeguards, can be approved or changed from the Aether TUI, remote
  chat, `archon chat` or GitHub comments with operator standing. Plain-language
  loosening needs a daemon confirmation bound to the originating channel.
  Agent messages, relays and outside GitHub requests confer no authority.
  Settings persist globally or per repository with an Authority audit feed and
  guarded undo, and the new `guide` tool serves the authority, settings and
  GitHub topics (#55).
- `/merge` in chat merges an item's pull request on the operator's request,
  pinned to the reviewed head. Requests GitHub queues are kept and settled when
  the merge lands or the pull request closes; confirmations settle atomically
  with the merge (migration 14) (#51, #57).
- Reviewer and timeout control: `model_plan` names delegated reviewers through
  `<stage>.review` under model policy, stages declare effort defaults (a higher
  effort needs a stated reason, and get_item marks it), and `stage_timeouts`
  on enqueue, update_item and steer_item bound each stage (#47).
- Fresh bases and `refresh_item`: in `pr` mode a new branch forks from a
  freshly fetched `origin/<base>`, leaving the operator's checkout untouched.
  `refresh_item` (`archon queue refresh`) merges a newer base into a finished
  item's branch and ships into the same pull request. Pull-request checks that
  never start (billing, no runner) raise a Blocker separately from checks that
  failed (#41).
- Drained upgrades and restarts (`archon daemon upgrade`, `daemon restart`
  and `/upgrade`), running/installed/latest versions in status, and explicit
  `status --check-updates` release checks (#37, #43). Daemon protocol 11.
- `repo add --github` and `/watch` register GitHub watching for a repository
  through Archon's dedicated Aether (#37, #43).
- Sustainable filesystem retention: detached daemon logs rotate by size and
  age (10 MiB, three archives, 14 days by default), settled item report/Lavish
  snapshots expire after `[storage] retention_days = 14` with live work, gates
  and questions protected, and status / `queue_status` report bytes by storage
  kind and the last GC's freed bytes. SQLite history and spend remain intact.

### Changed

- Codex usage is an estimate since Aether 1.0.9: a Codex turn bills $0 and
  carries its list-price dollars as `estimated_cost_usd`. With the default
  `count_estimated_cost = true` budgets count it as before, so a Codex-heavy
  item stays bounded; with it off, Codex counts $0 toward budgets. Learning,
  model evidence, a finished item's reported cost and benchmark costs now
  always use the API-equivalent total, billed plus estimated, so a Codex
  stage never looks free. `archon cost` and `cost_report` add
  `≈ $X API-equivalent` when budgets leave estimates out. Older records keep
  their list-price cost and read as before, and outcomes captured while
  budgets left estimates out are re-priced with them when learning reads them.
  A benchmark cost stays marked when unpriced work has no estimate covering it.
- Agent cargo builds are lean and per item: each item builds into
  `<data>/cache/<repo>/items/<item>/cargo-target`, kept across retries and
  deleted by archond when the item ends (unreadable subdirectories included);
  `archon gc` sweeps ones whose item is final or gone, and the feed and
  `archon status` report the bytes freed. archond's cargo config turns off
  incremental builds and uses line-table debuginfo for dev and test. The
  shared per-repository directory is now opt-in (`[worktrees] shared_cache =
  true`); `[worktrees] item_cache`, `lean_builds` and the per-repository
  `[cache] item`, `lean` switches turn the rest off. `GcReport` gains
  `item_caches` (defaulted, so older clients still decode it).
- Artifact retention defaults to 14 days. Existing tighter worktree/cache
  defaults stay unchanged; zero durations disable their configured expiry.

### Fixes

- A review-holding stage whose plan names no reviewer models is told to use
  the models its item's policy allows other than its own, within the effort
  cap, or its own model when the policy allows no other. Before, it was told
  to pick a cost-reporting model, which single-model items (the fast-tier
  smoke preset, or a repository narrowed to one model) could not follow, and
  their reviewers were cancelled (#58).
- A review holder whose plan names no reviewer models is now told to use a
  model its item's policy allows: another than its own where there is one,
  else its own. It was told to find a different priced model, which a
  single-model allowlist forbids, so such items failed or delegated reviewers
  Archon then cancelled. The stale claim that Codex usage arrives unpriced is
  gone.
- Refreshes map steered build/implement models and reviewers onto the refresh
  pipeline, fill missing choices within model policy, and skip proposal and
  report gates while keeping review, merge and tools. Refreshing a finished
  run (including a retry) works after its prompt templates expire: the base
  branch is retained separately, with the configured repository base used
  for older runs whose metadata is already gone.
- Upgrades drain before replacing binaries, keeping the old CLI and agent
  tools compatible with archond while running stages finish. Dispatch stays
  held during installation; an expired drain installs nothing unless requeue
  was requested.
- Update checks probe both programs' installed and latest versions concurrently,
  with a 15-second limit per probe within the client's 60-second timeout.
- The multi-repository currency benchmark runs its ledger through Cargo,
  honoring worktree configuration and `CARGO_TARGET_DIR`.
- Reviewers' experiment copies now go in a directory Archon owns on its data
  disk, `<data>/experiments/<item>`, instead of wherever `mktemp -d` puts
  them, which is often a small `/tmp` the whole machine shares. Archon creates
  the directory before a stage that can review starts and names it in the
  contract. It deletes the directory once the item has finished and its
  agents, and every agent they started, have stopped. `archon gc` removes any
  a crash left behind, and never follows a symlink there.

## 1.2.3

Released 2026-10-15.

Your corrections now teach Aether's memory: with Aether 1.0.8, a quality
correction tells Aether which recalled memories concerned the corrected stage,
and a memory you name is ranked a little lower. Stages of a repository share
one build cache, and a single switch turns dollar budgets off. Reviews retry
less and finish sooner. The store migrates automatically on first start
(migration 12); older Archon binaries refuse the migrated store, so keep 1.2.3
once you have run it. Daemon protocol 9.

### Added

- Workspace hygiene: stages of a repository build into one shared cargo
  target directory (`<data>/cache/<repo>/cargo-target`, opt out with
  `[cache] shared = false`), `archon gc` and the periodic pass also remove
  idle shared caches and expired artifacts and report the bytes freed, and
  stages publish files (`publish_artifact`, `list_artifacts`,
  `read_artifact`) to a size-bounded per-item store that outlives the
  worktree; dependents are told its path.
- `[limits] budgets_enabled = false` (or `archon queue caps --budgets off`,
  until archond restarts) turns every dollar budget off: item budgets, the
  daily and total admission holds and the distillation reservation stop
  enforcing, no `cost_budget` goes to Aether for new stage agents, and
  usage without a dollar cost (every Codex model) no longer blocks a run.
  Spend is still recorded and reported, `archon status` and `queue_status`
  say `budgets: off`, and a `budget_usd` set meanwhile is accepted with a
  note that it is not enforced. The default is unchanged. Daemon protocol 9.
- Quality corrections tell Aether which recalled memories hurt the corrected
  stage. Delivery happens in the background and resumes after a restart or
  reconnect. Undo retracts the feedback, and `learning why` shows delivery
  progress and reasons for skipped or unconfirmed feedback.

### Fixes

- A review holder that named only its latest delta reviewers no longer fails
  its stage for not naming the earlier whole-change review they rest on.
  Archon now finds that anchor among the reviewers the holder itself delegated,
  checks them exactly as named ones (a cancelled review, a commit the branch
  does not hold or an unanswered fail still refuses), and records them as
  `review.implicit_reviewer_agents`. Only named passes count toward the review
  level. It looks only for an agent that ran no other attempt of the run, once
  none of its reviewers is still running, and refuses when Aether cannot show
  one of their results.
- Reviewers run each experiment's repeats under one 30-second limit, not one
  limit per repeat. Their scratch copies hold tracked files only (no build
  outputs), come from `mktemp -d` instead of a literal `/tmp` path, and are
  deleted afterwards. The contract now says outright that the project's own
  build and tests run uncapped. In a benchmark, one reviewer's 40 capped runs
  outlasted the whole task, and agents kept filling the shared `/tmp`.

## 1.2.2

Released 2026-10-15.

With Aether 1.0.6, agents in registered repositories now share memory with your
direct Aether sessions in the same checkout. Review rounds are faster without
being weaker, and the bench reports timed-out work and incomplete costs
honestly. No store migration: update in place.

### Added

- Agents in registered repositories share memory with direct Aether sessions using
  the registered checkout (with Aether versions that advertise `repository_root`).
  Old memories under the short name can be moved with
  `aether memory alias <name> --root <checkout>`.

### Fixes

- A run whose registered checkout has gone missing fails with the path and how
  to recover (restore it there and retry the item), instead of retrying.
- Review rounds are faster without being weaker. Reviewers run each ad-hoc
  experiment, such as a mutant, under a 30-second timeout, and a hang counts as
  caught. On a blocking finding the agent cancels the reviewers still reading
  and fixes it at once. Each cancelled reviewer is replaced by a new review of
  the whole change; a finished review is checked again only on the fix. Tests
  of blocking code must fail in seconds instead of hanging.
- A reviewer's verdict that marks an abbreviated commit with a trailing `...`
  or `…`, such as `"head": "5d240fa..."`, is now accepted. Before, a passing
  review written that way failed the stage. The id must still name a commit
  in the run's workspace.
- A `model_reasons` key that is the pipeline name, such as `direct`, instead of
  a stage id such as `implement`, is still refused. The error now says that
  keys are stage ids of the chosen pipeline and lists them.
- A benchmark trial that hits its deadline keeps its verdict. For Archon, its
  last committed branches are now graded as well and reported apart as
  "graded on timeout", never as a pass. `quality-ledger-transfer` now has 20
  minutes for every arm.
- The bench's grading on timeout failed every time: the verdict's grading left
  its git worktree registered, so the second checkout at the same path was
  refused. Grading now prunes it.
- A review holder is told to name every reviewer its coverage rests on,
  earlier whole-change passes included. Naming only the last delta reviewers
  was refused and cost a retry.
- Reviewers run each mutant or probe in a copy under `$TMPDIR` (else `/tmp`),
  so experiments honour a private temporary directory and never touch the
  shared workspace.
- The bench now marks a cost with `≥` when Aether reports it incomplete
  (`cost_gap`, such as a parked Claude Code coordinator), instead of showing it
  as exact. A total or mean that also includes estimates is marked `*`, since
  an estimate is no bound; `chart.json` and the history CSV carry it as
  `cost_bound`.

## 1.2.1

Released 2026-10-15.

You can now tell Archon that a stage of a finished run got it wrong. For a
quality correction it can attribute, it then trusts the model that did that
work less for that kind of work in that repository, and it can retire the
Aether memory behind the mistake. Every correction can be undone, and review
is never lowered. Agents can also start with a lean host context, which needs
Aether 1.0.5. This release migrates the store one-way: read "Upgrading"
before you update.

### Added

- `archon learning correct qi_… --run prun_… --stage <stage> --cause <cause>
  --reason <text>` records the operator's correction of one stage of one
  finished run. A `quality` correction counts that stage's one producing
  model choice as unsuccessful, once, in its repository and routing context,
  for 90 days; an ambiguous history is recorded with no model penalty, and
  the receipt says why. `archon learning why`, `undo`, `restore-memory` and
  `retry-memory` show and reverse it. Agents are refused.
- `--forget-memory mem_…` forgets that one Aether memory in the Aether
  instance `archond` last connected to, which must speak Aether protocol 15
  or newer, and keeps a receipt. Archon stores the memory's ID and state,
  never its text.
- A repository cohort with a correction reads only runs of the last 90 days,
  never pools global evidence, and explores no other model while a
  correction is active.
- Add opt-in `[aether] host_context = "lean"` for new agents. On supported
  Aether versions, Claude Code skips skills and non-Aether host MCP servers;
  Codex ignores the setting. Full remains the default. Older daemons receive
  no new wire field, with one log warning and a doctor check explaining the
  fallback. Stage records and model evidence retain the effective context.
  On the bench's smoke tasks with Claude Haiku, lean passed as many tasks
  as full (13 of 16 each), with 33% less reported input and 30% lower
  known cost. One lean run's accounting is incomplete, so these figures do
  not establish the true all-in saving.

### Fixes

- `archon-bench --dry-run` no longer reads the version of the default
  `aetherd`: it takes its sockets only from the private sandbox the
  preflight checked, and probes nothing without one.

### Upgrading

The store migrates to schema 11, which adds the `operator_feedback` table.
The migration is one-way: once the new `archond` has started, a 1.2.0
`archond` refuses the store ("store schema version 11 is newer than this
archon supports (10)"). Back it up first:

1. `archon daemon stop`. `archon` and `archond` speak protocol 8, so the
   1.2.0 `archond` must stop before the binary changes.
2. Copy `archon.db` from the data directory (`~/.local/share/archon` by
   default) to a name of your own, such as `archon-1.2.db`. If an
   `archon.db-wal` lies beside it, copy that too, as `archon-1.2.db-wal`.
3. `archon update`. The next command that changes something starts the new
   `archond`.

To go back to 1.2.0, see "Back up before a release that migrates the store"
in [docs/install.md](docs/install.md): stop `archond`, run `archon update
--version v1.2.0` and put the copy back. What the new release recorded since
is lost, its corrections included. A memory a correction forgot stays
forgotten in Aether: run `archon learning restore-memory` before going back,
or restore it later with Aether's `/memory` (`u`).

## 1.2.0

Released 2026-10-14.

1.1.0 was not published on its own, so this release carries all of it: read
[its notes](https://github.com/mengsig/archon/blob/v1.2.0/CHANGELOG.md#110)
too. On top of 1.1.0, one `archond` serves a data directory, a command that
only reads no longer starts one, and the orchestrator spends fewer turns and
less waiting on each request. On the bench's smoke tasks, with Claude Haiku,
the orchestrator's relay of an outcome fell from 9.9 to 4.6 seconds with no
task failing.

### Upgrading

- From 1.0.x: follow "Upgrading" under 1.1.0. Its store migration is
  one-way, so back up `archon.db` first.
- From a 1.1.0 build: `archon daemon stop`, update the binary, then
  `archon orchestrator restart`, which starts the new `archond` and gives the
  orchestrator the new prompt. An installed binary updates with `archon
  update`; one built with Cargo is rebuilt from the v1.2.0 source.
- A command that only reads, such as `archon status`, now exits 1 when
  `archond` is not running: start it with `archon daemon start`.
- Keep the config directory, data directory and socket all at their
  defaults or all elsewhere. A command that would start `archond` over a
  mix fails, even when all three variables are set; symlinks and `..` are
  resolved first. `archon daemon run` still starts, with a warning.

### Fixes

- Two `archond`s could run on one data directory under different sockets,
  and each undid the other's work. `archond` now holds a lock on
  `<data>/data.lock` from before it opens the store until it exits, and
  writes its pid and socket into it. A second one exits with an error that
  names them. `archon gc --offline` and tools that open the store to write
  hold the lock shared, so they and `archond` exclude each other; read-only
  opens, such as `archon lessons` without `archond`, take no lock.
- A command that only reads (`status`, `questions`, `log`, `cost`,
  `model-evidence`, `queue list`, `queue show`, `queue wait`, `queue caps`,
  `repo list`, `initiatives`, `autonomy`, `github-watcher`, `orchestrator
  status`, `reports`) no longer starts `archond` or Archon's `aetherd`.
  Without a running `archond` it prints ``archond is not running (start it
  with `archon daemon start`)`` and exits 1. Commands that change
  something, the TUI and the chat still start both, and now say so on
  stderr with the data directory and socket. `archon mcp` no longer starts
  `archond` for a read-only tool call either. The guide lists the rule under
  "Which commands start archond".
- Where the config directory, data directory and socket mix default and
  other locations, such as a private config and socket over the default
  data directory, no command starts `archond` automatically any more: one
  started there would serve the default store under the private socket. Such commands fail and
  name the variables, reads add the same note, `archon mcp` does not
  autostart, `archon gc` does not collect offline, and `archon doctor` warns
  in a new `locations` check. `archon daemon run` still starts, with a
  warning. Set all three together, or none. A symlink or `..` that leads to
  a default location counts as that default.

### Changes

- `archon status --no-start` is what `archon status` does now. The flag is
  still accepted and hidden.
- The one-time repair of an old `archon` MCP registration in Archon's own
  Aether instance now runs on the first command that starts `archond`
  (`archon daemon start`, or any command that changes something), not on a
  read.
- The orchestrator hears of the last unfinished item's outcome without the
  two-second coalescing window, as no other outcome is coming to share the
  turn.
- The orchestrator queues a clear change without first fixing or testing
  it, and relays a success without checking it again with git. Its prompt
  names `autonomy.review`, which it set at the top level and was refused.
  A brief now starts with the request's own words.
- The orchestrator is told its workspace is its working directory, and to
  read a repository's code in its mirror, never searching the disk for it.

## 1.1.0

Not published on its own: its changes ship in 1.2.0.

Work needs fewer agents and fewer tokens, and you can change it while it
runs. `archond` now pushes and opens the pull request itself. The
orchestrator answers code questions from its own copy of your repositories
and delegates research to helpers. `archon queue steer` changes a running
item without restarting it. Dependent changes stack, a change across
repositories is one initiative, and `archond` learns which models pass for
each stage.

### Upgrading

The store migration is one-way: once 1.1.0's `archond` has started, a 1.0
`archond` refuses the store. Back it up first:

1. `archon daemon stop`.
2. Copy `archon.db` from the data directory (`~/.local/share/archon` by
   default) to a name of your own.
3. `archon update`. It also says when your Aether is too old (`aether
   update`).
4. `archon setup`. With Archon's own Aether instance, the first `archon`
   command repairs the `archon` MCP server and restarts that `aetherd` once.
   Shared mode: `archon setup` registers the server when it is missing and
   says what an existing one lacks; add `send_caller_meta = true` to it in
   your Aether config and restart your `aetherd`.
5. `archon aether mcp refresh archon` (shared mode: `aether mcp refresh
   archon`), so Aether lists 1.1.0's tools, then `archon orchestrator
   restart`. `archon doctor` reports a registration that still lists other
   tools than this `archon` serves, and the refresh that fixes it.

Eight built-in pipelines are gone (see "Breaking changes"). An item queued
on one fails when it would start, naming the pipeline to use: let such items
start before you update, or enqueue them again on `direct` or `adaptive`.
Point a repository's `default_pipeline` that names one at its replacement.

To go back to 1.0.1, see "Back up before a release that migrates the store"
in [docs/install.md](docs/install.md): stop `archond`, install 1.0.1 and put
the copy back. What 1.1.0 recorded since is lost. A running orchestrator
keeps the prompt and tools it started with until `archon orchestrator
restart`: until then it cannot delegate, steer, stack or use `adaptive`,
`direct` or its mirrors.

### Breaking changes

- **Eight built-in pipelines are folded into `direct` and `adaptive`.**
  `quick-pr`, `default-pr-review` and `strict-pr-review` are `direct` at
  review level `none`, `standard` or `strict`; `bugfix`, `docs`,
  `test-coverage` and `dependency-upgrade` are `direct`; and `team-pr` is
  an example to copy, `docs/examples/pipelines/team-pr`. Naming one is
  refused with its replacement unless a pipeline of yours has that name. A
  run already going finishes on the pipeline it started with. An item that
  names no pipeline runs `direct`, at the level it asks or your default
  review level, so with no knob set it is reviewed once, as on
  `default-pr-review`; the review level no longer picks a pipeline.
  `refactor`, `performance` and the pipelines that do not ship stay.
- `archon` and `archond` speak protocol 7 (1.0.1 spoke 5), and a client and
  a daemon of different protocols refuse each other ("upgrade the older
  one"): restart `archond` after updating.
- The built-in pipelines have no `ship` stage. A model plan, `--goto` or
  `--remove` naming `ship` for one of them is refused. Items queued or
  retried from 1.0.1 drop their `ship` model plan entry by themselves. A
  pipeline of your own that ends in a `kind = "ship"` stage keeps working.
- `[limits] max_parallel_agents` defaults to 8, up from 3. A config that
  sets it keeps its value.
- `archond` needs git 2.38 or later for the git it runs itself; `archon
  doctor` checks it.
- A cancelled item no longer wakes the orchestrator: it reads the
  cancellation at its next turn. Failures, blockers, successes, items
  tagged `notify` and GitHub requests still wake it, as in 1.0.1, but a
  routine success while other items are queued or running waits, up to 5
  minutes, for the last of them, so one turn reports them together. The feed
  shows each outcome at once. The new `[orchestrator] wake_on_success =
  false` leaves routine successes for its next turn.
- In dedicated mode `archon daemon stop` stops Archon's own `aetherd` after
  `archond`; `--keep-aether` stops only `archond`. `--aether` and `--all`
  still work, and are still refused in shared mode.

### Shipping and review

- **`archond` ships; no agent does.** One stage, usually the last that
  commits, returns a ship record (`commit`, `tree`, `checks`, the pull
  request's `title` and `body`). Once every stage has passed, `archond`
  checks the worktree (the run's own branch, clean, exactly the recorded
  tree, every new commit under the repository's git identity), pushes
  without forcing and without hooks, and opens or reuses the pull request
  with `gh`. That saves about 40 seconds and 166,000 input tokens per item.
  `local` mode runs the same checks and pushes nothing, and `merge = auto`
  asks GitHub to merge once checks allow. An item succeeds once its pull
  request is open: `archond` does not wait for CI or repair a failing check.
- **No program a repository or an agent configures runs as `archond`.**
  Delivery, restacking and worktree removal read files only through
  `archond`'s own git directory under `<data>/daemon-git`, over the
  repository's objects, with no hook, filter, merge driver, fsmonitor,
  `core.sshCommand` or credential helper from the repository or a
  `.gitattributes`. Push and fetch use your global git config and
  `GIT_SSH_COMMAND`, and every git command has a time limit.
- New worktrees and read-only snapshots are checked out through that same
  git directory, so no hook and no filter that a repository or an agent
  configures runs as `archond`. Your own global filters, such as Git LFS,
  still apply.
- Untracked caches (`__pycache__`, `*.pyc`, `.pytest_cache`, `.mypy_cache`,
  `.ruff_cache`, `node_modules`, a top-level `target`, and
  `worktrees.cache_dirs`) no longer keep a finished worktree from being
  removed. Untracked source still does. A work stage is told to commit no
  build cache either: parallel branches that each committed `__pycache__`
  conflicted.
- The push sends the commit the checks proved
  (`<commit>:refs/heads/<branch>`), not whatever the branch holds by then,
  and a stacked run missing its parent's commit is refused before anything
  leaves. The git identity commits must carry is recorded at `archon repo
  add`, and again by `archon repo set <repo>`, which with no option
  records only that; a repository added before 1.1.0 has it recorded at
  its first delivery. A `user.email` an agent sets later does not count.
- A refused delivery fails the item as `stage ship: <what to change>`.
  What only you can fix (no `origin`, a lapsed `gh` login, a branch rule)
  is a blocker. Network and GitHub failures are retried five times, and the
  retries survive a daemon restart. Delivery survives a restart and a retry
  without opening a second pull request.
- Auto-merge is owed until GitHub takes it: a failure is retried for about
  two hours, and a refusal is one blocker saying the pull request is
  delivered but will not merge by itself. The feed says "auto-merge is on",
  never that a delivered pull request merged.
- Your own pipeline opts in with `[pipeline.ship] stage = "<id>"`;
  `docs/examples/pipelines/bugfix-tdd` shows how.
- **New built-in `direct`**: one agent implements a change one author can
  make and check, whatever its size, runs the checks it affects and
  commits. It is the cheapest pipeline that ships, and the one an item that
  names no pipeline runs. There are 10 built-ins.
- **New built-in `adaptive`**: one lead sizes the work, delegates the parts
  worth splitting, integrates them, and has the integrated diff reviewed by
  fresh reviewers at the item's review level.
- **The review level belongs to the item.** `none`, `standard` or `strict`
  is no, one or three independent reviewers in `adaptive` and `direct`,
  within your autonomy ceiling. A pipeline whose review stages are its own
  refuses another level.
- **A review pass is checked, not believed.** The lead names each
  reviewer's agent id, and each reviewer returns a structured verdict on
  the commit it read. Archon accepts only completed direct children, and
  every commit it delivers must have been read by enough passing
  reviewers. When the reviewed stage also writes the ship record, the
  commit they passed must hold the tree that ships. A failed verdict
  stands until a later pass reads past it, and a fix can be reviewed as a
  delta, also when the review of an earlier fix failed. A review of an amended commit supersedes the verdict on the commit
  it replaced, instead of failing the run.
- **A model plan is optional.** A stage left out gets the learned choice,
  else the orchestrator's model where your policy allows it, else the first
  allowed model. The item shows the filled plan.
- **A stage can hand a task back** with `ESCALATE:` (too large or risky for
  its pipeline, with a recommendation) or `BLOCKED:` (what it needs from
  you). Nothing ships, and the orchestrator moves the item to a pipeline
  that fits.
- Reviewers and verifiers rely on a full-suite result only when it names
  the tree they review (`git rev-parse HEAD^{tree}`), and otherwise run the
  suite themselves.
- The contracts of all built-in stages together are 15 % shorter, with
  every safety rule kept.

### Orchestrator

- It answers, delegates or queues, taking the cheapest that fits. A
  question about your code needs no item: it reads a **mirror**, a local
  clone of each registered repository at its base commit, with no remote,
  no hooks and a hook that refuses any push. Its git directory is under
  `<data>/mirror-git`, out of a helper's reach, so nothing a helper writes
  runs as `archond`. A finished item refreshes its own repository's mirror,
  and your next message refreshes them all. A refresh that fails is said
  once, and holds nothing up.
- Wide reads, research and second opinions go to **helpers** through
  Aether's `delegate`. A helper works in a mirror or a scratch directory.
  It is cancelled if it lands in a registered repository or a worktree,
  or runs a model `[models]` refuses. Helpers count toward budgets, not caps.
  A helper may delegate once more. Every change to a repository is still an
  item, under the pipeline's gates, the caps and the autonomy ceiling.
- It is woken for a failure, a blocker, a success, an item tagged
  `notify`, a GitHub request and a finished initiative. Other news comes
  with its next turn, and a routine success waits for the work still
  running. Urgent news (your answer, a blocker, an opened gate, report
  feedback, an escalation, a budget hold) is delivered at once instead of
  waiting out the coalescing window. A message of yours reaches it after
  the news held for it: `archond` delivers that news first, waiting up to
  10 seconds.
- It sends any change one author can make and check to `direct`, whatever
  its size, and sets the review level by risk: none when the change's own
  tests prove it. It queues a clear change without reading the code first,
  and relays a success in a line, without checking again what `archond`
  checked.
- `list_pipelines` shows a line per pipeline, and a pipeline named in the
  call in full: a few hundred bytes instead of several kilobytes.
- Its prompt is 12 KiB, down from 19, and its tool descriptions are 18.0 kB,
  down from 30.1: about 5,000 fewer tokens in every context. Directives are
  sent in full once, then only as changes.
- Only the current orchestrator may call Archon tools that change
  something. A replaced orchestrator, a helper or a stage agent is refused.
  The helpers of a replaced orchestrator are cancelled.
- A stage agent's `message_orchestrator` is written to the feed whole, and
  an escalation shows in `archon chat` as a blocker.

### Steering and the fix loop

- `archon queue steer <id>` and `steer_item` change an item without
  cancelling it. `--note` amends the brief for every agent working on it;
  `--model`, `--effort`, `--budget-usd` and `--extend` change the running
  stage; `--abort`, `--remove`, `--insert` and `--switch` change the stages
  still to come. The model policy, the budgets and the required review hold
  as for an enqueue. While a run delivers, only a note is taken, and no
  steer may leave a run with nothing to ship. A steered run survives a
  daemon restart.
- A failed item given `--insert` or `--switch` is queued again on its own
  branch, with what it committed. `archon queue show`, `queue list`,
  `status` and `get_item` name the pipeline a steer switched an item to.
- Every steer is kept with the item: who made it, when and what it
  changed, including a review level it raised or lowered. A steer is not a
  verdict on the work: learning does not count it against a model.
- The implementer is kept through its fix loop: it waits while the review
  runs and then gets the findings, with its context intact, and the fix
  attempt's own budget on top of what it already spent. A fix whose final
  message leaves out the ship record is asked for it once before the stage
  fails. Reviewers stay fresh. A stage's prompt carries `## Handoff from
  earlier stages`.

### Stacked changes and initiatives

- An item that `depends_on` an unmerged item of its repository is stacked
  on it: its branch forks from the parent's, its pull request targets the
  parent's branch, and its reviewer sees the diff from that base. Once a
  parent merges, `archond` retargets the child and merges forward, never
  force-pushing. A conflict queues a fix item, which never runs beside its
  item. Restacking merges in `archond`'s own git directory and writes
  nothing on a conflict. Only a dependency that shipped is stacked on.
- GitHub is asked once per repository per maintenance pass, and a merged or
  closed pull request is not asked about again. A stack or initiative whose
  maintenance fails is its own blocker, told once, and no longer stops the
  others.
- A change across repositories is one **initiative**: `enqueue_initiative`
  creates all its members or none, with a shared contract of up to 2 KiB,
  and `update_initiative` appends to the contract or replaces it; running
  members get the whole new text. An atomic initiative opens draft pull
  requests and readies them together once every member passed. It never
  merges them: you merge the set. A failed member fails the initiative and
  holds its queued members. Members build at once against the contract
  unless one waits (`after`) for another's code, and `initiative_finished`
  carries each member's outcome, so no member needs reading.
- `archon initiatives` lists them, `create <file>` starts one from a JSON or
  TOML file, and `update <id> --append-file` or `--contract-file` extends
  or replaces its contract. `show`, `update`, `cancel` and `retry` take an
  `ini_…` id or its start, as item commands do.

### Learning

- `archond` records every finished run's outcome, cost, wall time, diff
  size and corrections: a retry, a rejected gate, a correction you send as
  `correction {"item":"qi_…","stage":"…","cause":"quality","reason":"…"}`
  and, for 14 days, a pull request review that requests changes or a close
  without merge. Only a `quality` correction counts against the stage it
  names: steers, scope, effort, infrastructure and budget do not. A stage
  whose review Archon refused counts as no pass.
- Learning never holds up a run. It happens after the run finished; a gap
  is filled by a recurring reconciliation, and a run whose record cannot be
  read is skipped with a marker. Costs come from the spend ledger, so they
  include what the provider settles after the run ends, and a stage steered
  to another model is recorded per model.
- A stage left out of a model plan gets the cheapest allowed choice whose
  pass rate is, with confidence, close to the best's, from runs of the same
  repository, pipeline revision, review level, task class (`task:<class>`)
  and diff size (`diff:small`, `medium` or `large`). Up to 10 % of items try
  another ready, allowed model, one with no history included; one clearly
  worse over five runs is not tried. A plan you wrote is never changed.
- `archon lessons` records, lists, edits, pins, retracts and accepts short
  lessons. A run's agents get at most six, quoted as untrusted advice. A
  lesson the orchestrator records names its source item, stays in that
  item's repository, and is proposed, with low weight, until a clean run
  confirms it or you accept it. Confidence decays from a lesson's last use,
  so age alone never retracts one that wins. Read-only `lessons` commands
  work with the daemon stopped.
- Every 20 outcomes of a repository queue a $1 errand that proposes lessons
  and pipelines: one per repository at a time, and at most $3 a day in all
  (`distill_daily_budget_usd`). History from before the update informs
  routing but is never distilled. `archon pipelines proposals` shows a
  proposed pipeline before `archon pipelines accept`.
- `[learning]` holds `enabled`, `distill_every`, `distill_daily_budget_usd`
  and `explore_rate`.

### Pipelines

- `allow_delegation = true` lets a stage agent delegate under `tools =
  guarded`. A delegating agent gets a `## Delegation` section: leaf children
  only, isolated workspaces for editing, the model policy, and the rules
  each child must be given. When it ends, Archon stops what it left running
  before the next stage starts.
- No stage agent sees Aether's schedule tools.
- `[pipeline.review]` declares the review a work stage holds.

### Speed and cost

- Independent runs start, spawn and ship in parallel, up to 8 at a time.
  A slow Aether call or `git push` holds back only its own run or
  repository.
- A usage update runs no dispatch pass unless a budget is set, and an early
  stage event is settled when its spawn is recorded.
- A stage's cost includes the agents it delegated to, shown per agent in
  `archon queue show`. A turn is charged what the provider billed instead
  of the higher of that and the list price. A stage resumed on a kept agent
  is charged only what that agent and its children spent during that
  attempt, not their earlier attempts again.

### Setup

- `archon setup` writes a `config.toml` with every key commented out when
  there is none.
- `archon doctor` warns about a pre-1.0 `archon.toml`, which is still not
  read, and reports an `archon` MCP server whose tools differ from the ones
  this `archon` serves, with the refresh that fixes it.
- `archon daemon stop --aether` waits until Archon's `aetherd` is gone.
- A detached start appends to the daemon log beside the socket
  (`archond.log`) instead of truncating it, after a line marking the start.
  Past 16 MiB the log moves to `archond.log.1` first. A failed autostart
  shows only that start's part.
- Under `--json`, a command line that does not parse prints the JSON error
  envelope (`invalid_argument`, exit 2) instead of clap's text.
- Limits that were fixed are now `[limits]` keys with the old values as
  defaults: `max_delegation_depth` (2), `max_agent_messages` (20),
  `initiative_members` (16) and `initiative_contract_bytes` (2048). Each
  refusal names its key.

## 1.0.1

Gates and questions can now be answered in the orchestrator's chat, so
Archon is usable from a surface that is only a chat.

### Answering from chat

- `/answer <n> <answer>`, sent to the orchestrator as the whole message,
  answers a gate or a question. `archond` applies it itself, through the
  same checks and with the same feed record as `archon answer`, marked
  `answered from operator chat`. For a proposal or report gate the answer
  is `approve`, `reject`, or any other text, which is feedback that sends
  the work back.
- When a proposal or report gate opens, the orchestrator restates it in
  chat: what is asked, a short summary, its number and the `/answer` line
  that answers it.
- A plain reply to a question the orchestrator asked itself is now recorded
  by the orchestrator, so the question leaves `archon questions`.
- This works in the terminal UI, and is what Archon provides for the remote
  app of an Aether that has one. See
  [answering in the orchestrator's chat](https://github.com/mengsig/archon/blob/main/docs/guide.md#answering-in-the-orchestrators-chat)
  and
  [using Archon from Aether's remote app](https://github.com/mengsig/archon/blob/main/docs/guide.md#using-archon-from-aethers-remote-app).

After updating: run the commands `archon update` prints. The last one,
`archon orchestrator restart`, gives the orchestrator its new instructions;
`archond` applies `/answer` without it. Then run `archon setup --resync`,
which lists the orchestrator's new `record_chat_answer` tool in Archon's
Aether registration. In shared mode, add `record_chat_answer = "mutation"`
to the `classes` table of the `archon` MCP server in your Aether config
instead.

Archon needs the same Aether as before: one that serves a protocol from 14
to 17.

### Known limitations

- Chat answers are off with `[aether] mode = "shared"`: there, a client
  that connects with the Aether daemon's `[listen]` token is the same
  `user` actor as you. `/answer` is refused with that reason; use
  `archon answer`.
- Only your own message counts, and only when `/answer` is all of it. The
  orchestrator cannot answer a gate, and it records a plain reply only for
  a question it asked itself.
- A command is applied at most once. If `archond` stops in the instant
  between reading it and applying it, nothing is answered; the question
  stays in `archon questions`, so send it again.
- The remote app has not been tested with Archon. A gate's Lavish page does
  not open on a phone, there are no push notifications for gates, and a
  device paired as an observer cannot answer.

## 1.0.0

First public release.

Archon runs coding tasks through a queue and review pipelines, with agents
on the [Aether](https://github.com/mengsig/aether) daemon.

### Queue and pipelines

- A persistent queue of work items across repositories, with priorities,
  dependencies, tags, retry and cancel. You describe work to the orchestrator
  (`archon`, `archon say`), or script it with `archon queue add` and
  `archon queue wait`.
- Sixteen built-in pipelines, among them `quick-pr`, `default-pr-review`,
  `strict-pr-review`, `bugfix`, `docs`, `team-pr`, `code-audit` and
  `design-doc`.
- Your own pipelines: a `pipeline.toml` and one Markdown prompt per stage,
  for every repository or for one. `archon pipelines check` validates them,
  and a pipeline with a built-in's name replaces it.
- Review and test gates with fix loops: a failed gate sends the work back a
  bounded number of times. A stage can fan out to independent reviewers, or
  to team roles that work in parallel.

### Worktrees and shipping

- Every item on a repository works in its own git worktree and branch, so
  parallel items and your checkout do not disturb each other.
- Two ship modes, set per repository: `pr` opens a pull request and `local`
  keeps the commits on the run branch.
- The build caches and worktrees of finished runs are collected
  automatically, and by `archon gc` on request. Nothing new starts while
  free disk space is low.

### Limits and control

- Caps on running agents, overall, per repository and per pipeline, and
  budgets per day, in total and per item.
- A model policy: the models that may run and the highest reasoning effort.
- An autonomy ceiling over five knobs per item: review depth, proposal
  first, report before the pull request, automatic merge and tool access.
  `archond` refuses an item above it, and only you raise it. Merging is
  manual by default.
- Operator gates: an item can wait for your approval of a proposal before
  implementation starts, or of a change report before the pull request.
- `archon status`, `cost`, `log`, `questions`, `answer`, `pause` and
  `resume`, and `--json` output for scripts.

### GitHub watcher

- `archon github-watcher` routes mentions of Archon on the issues and pull
  requests of watched repositories to the orchestrator, which answers
  there. Only people with write access or more can ask, an allowlist can
  narrow that, and only the logins you list as operators speak with your
  authority.

### Reports and interfaces

- Lavish reports: proposals and change reports are HTML pages, shown as
  annotated review pages when `lavish-axi` is installed. Without it the
  files and `archon answer` do the same job.
- `archon` opens the terminal UI: Aether's TUI on the orchestrator, in a calm
  view that keeps replies and decisions and hides tool detail. `archon tui`
  is the same with options.
- `archon chat` is a quiet line chat with the orchestrator, for SSH, scripts
  and pipes. A bare `archon` opens it instead, and says why, when it is not
  on a terminal or `[aether] address` is set.

### Install and update

- `install.sh` installs a release binary for Linux (x86_64 and aarch64,
  statically linked) or macOS (Apple silicon and Intel), checks its SHA-256,
  and offers to install Aether.
- `archon update` replaces the installed binary with a newer release;
  `--check` only reports, and `--version` installs one release exactly.
- `archon setup` prepares Archon's own Aether instance, and `archon doctor`
  checks the installation.

### Known limitations

- Archon is not a sandbox. Agents run as your Unix user, and an agent's
  shell can run the operator CLI. Read the
  [trust model](https://github.com/mengsig/archon/blob/main/SECURITY.md#trust-model)
  before you widen access.
- Budgets are best-effort: spend is counted as it is reported, so a running
  turn can overshoot.
- The terminal UI shows the orchestrator's transcript, not Archon's feed.
  Notices, questions and item outcomes appear there as the orchestrator
  restates them, and an operator gate is answered in Lavish or with
  `archon answer`, not in the terminal UI. See
  [what the terminal UI shows](https://github.com/mengsig/archon/blob/main/docs/guide.md#what-the-terminal-ui-shows-and-what-it-does-not).
- Linux and macOS only, and macOS is not covered by CI.
