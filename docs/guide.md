# User guide

Start with the [README](../README.md) for installation and a first pull request.
This guide keeps the detailed operating instructions. Paths below use Linux
defaults; see [configuration](configuration.md) for macOS and directory overrides.

## Runtime and model selection

Archon composes prompts and manages work; Aether runs the model turns.
Its native engines use Claude Code and Codex, and configured Aether
providers can also supply models. `archon aether models` shows availability.
If you are already signed in to Claude Code or Codex, neither Archon nor Aether needs a separate login for that engine.
The orchestrator chooses a model and effort for every stage, taking account
of complexity, risk, operator instructions and recorded cost evidence.
Pipeline nudges are advice, not enforced model choices. It records a short
`model_reasons` explanation and can query `model_evidence`. You predefine
no models or tiers: every model Aether reports ready may be chosen unless
`[models]` in the config narrows that. The daemon checks each choice
against that policy, the caps and the budgets.

The SQLite store preserves the queue and run state. Work-creating Aether
requests use idempotency keys so replay after a restart does not create a
second agent for the same request. Archon uses Aether's public protocol.
By default its dedicated Aether instance keeps Archon's tools separate from
your ordinary Aether instance.

## How it works

```
you ─ archon chat ─▶ archond ──▶ Aether ──▶ orchestrator agent
                        ▲                       │ archon MCP tools
                        └───────────────────────┘ (enqueue, notify, ask_operator, …)
                        │
                        ├─ backlog, caps, budgets, model policy (SQLite)
                        └─ pipeline runs ──▶ stage agents in per-item git worktrees
```

1. You tell the orchestrator what you want: in the terminal UI (`archon`),
   in the line chat (`archon chat`) or with `archon say`.
2. The orchestrator decides how the request is done, taking the first of
   these that fits: answer it directly, reading your code where that takes
   it, hand it to a helper agent, or queue it through a pipeline, a large
   request as a backlog of items.
3. For queued work it calls `enqueue` once per unit of work, choosing a
   repository, the pipeline that fits and a model and effort for each stage.
4. `archond` dispatches items as capacity allows. It creates a git worktree
   for each item and runs the pipeline's stages as Aether agents.
5. The pipeline enforces its own review and test gates and fix loops.
   `archond` posts every outcome and blocker to your feed itself, and wakes
   the orchestrator only for those it has something to do about.

### What the orchestrator does without queueing

Answering needs no item, and neither does reading your code. The
orchestrator answers what it already knows. For a question about a
repository it reads the code itself and answers in the same conversation.
For research on the web or in documents, a wide read, a comparison, a
draft or a second look at a result it delegates to a helper agent (Aether's
`delegate`). No worktree is made and nothing is shipped.

It reads code in a mirror: for every registered repository `archond` keeps
a clone at `~/.local/share/archon/orchestrator/repos/<name>`, checked out
at the base branch. A mirror holds committed work only, has no remote and
is read-only, so nothing done in it reaches your checkout, your branches or
GitHub, and a change goes through an item. If an agent writes into one
anyway, `archond` puts it back and says so in the feed. To delete a mirror
by hand, run `chmod -R u+w` on it first.
`archond` refreshes it when an item finishes and when you write to the
orchestrator, and says so in the feed if a refresh fails; the orchestrator
is told as well, so it knows when what it reads may be behind. The `ask`
pipeline is still there for a question you want answered as a recorded
item, but nothing needs it.

Every change to a repository is an item, so the pipeline's
gates, your ship mode, caps and autonomy ceiling apply. There are two build
modes. `direct` is the quick build: a lead builds, alone or with workers,
with no review, and Archon opens a ready pull request. `adaptive` is the
high-quality build: one lead that keeps its context through fixes or
integrates independent parts, with review at the item's level. The
orchestrator picks the cheapest pipeline that fits: `direct` for a change
one author can make and check, `adaptive` for risky work (concurrency,
locking, security, migrations, public APIs, CI) and anything that needs
review, `swarm` for a change that splits into three or more independent
parts, and a heavier one only when the work clearly calls for it. How much
review an item gets is a choice of its own, set by risk rather than size,
and never applies to `direct`: see [Autonomy levels](#autonomy-levels). The orchestrator adds no review on top
of a pipeline, and when work was split into parts it has the integrated
result reviewed once, with a depth that follows the risk.

Enqueue may return advice alongside the queued item. For `direct`, Archon
suggests the `adaptive` pipeline when the title or brief puts a change verb near
wording about concurrency, locking, migrations, security, or a breaking
public format change. A risk word on its own is insufficient. For any
pipeline, Archon suggests one item per fix when the title or brief lists
at least two distinct numbered or bulleted fix entries, or distinct
change labels such as `R2-3` and `R2-5`. The advice is part of the
enqueue response only.

What to know about helper agents:

- A helper works in one mirror, or in the orchestrator's scratch directory
  when it reads no code, and never in your checkout. To build or try
  something it gets its own copy of the mirror (Aether's isolated
  workspace). `archond` cancels a helper that Aether placed in a registered
  repository or among the items' worktrees, also when the path only leads
  there through a symlink, and posts a blocker. This checks where the
  helper was placed; what a native agent's tools can reach beyond that is
  up to Aether
  ([`docs/ARCHITECTURE.md` §17](ARCHITECTURE.md#17-aether-limitations-and-how-archon-handles-them)).
- A helper must use a model and effort that `[models]` allows and that the
  repository whose mirror it reads does not refuse in its own `[models]`.
  Another repository's policy does not apply to it. One outside is
  cancelled. Its spend counts toward your daily and total budgets. Helpers
  are not counted by `max_parallel_agents`; the orchestrator is told to
  stay within that cap, and the daemon does not enforce it.
- A helper may hand part of its work to a helper of its own, once.
  `archond` cancels an agent a third delegation below the orchestrator.
- Helpers cannot queue, cancel or change anything in Archon: those tools
  answer only the current orchestrator (see
  [After upgrading](#after-upgrading) for what that depends on).
- Helpers belong to the orchestrator agent. `archon orchestrator restart`,
  and any recovery that replaces the orchestrator, cancels them. A cancel
  Aether could not take is kept and retried until Aether confirms it.
- A GitHub request without operator standing is never delegated: the
  orchestrator answers it itself, from that repository's mirror when it
  takes code. Its prompt says so; `archond` cannot tell which request a
  helper serves and does not enforce it.
- A helper's result reaches you through the orchestrator: in its reply to
  the message you sent when it waited for the helper, otherwise as a
  notification. Such a reply is two lines in the chat: what the orchestrator
  said before it waited, then the answer.
- If the orchestrator has no `delegate`, or Aether refuses a delegation, it
  says why and uses the `ask` or `errand` pipeline instead.

### Pipelines the orchestrator writes

When you keep asking for the same shape of work and no pipeline captures it,
the orchestrator writes one into your user pipelines directory
(`~/.config/archon/pipelines/`), checks it with `archon pipelines check` and
tells you its name. It never overwrites a pipeline it did not write. A
pipeline inside a repository (`<repo>/.archon/pipelines/`) is committed with
the repository, so there it only proposes the pipeline and waits for you.

Preferences that should outlast a conversation are kept in two places: a
standing instruction becomes a directive (`archon autonomy` lists them),
which every future orchestrator reads, and what it learned about how you
work goes to Aether's memory.

### After upgrading

A running orchestrator keeps the prompt, tools and workspace it was created
with, also across Aether's `restart`. When an upgrade changes its prompt
or tools, `archond` starts a fresh generation at its next idle moment, as
`archon orchestrator restart` would; run that yourself to change the
workspace or to catch up sooner.

Archon's tools that change something answer only the current orchestrator,
and `archond` knows who is calling only when Aether names the agent behind
each call: `send_caller_meta = true` on the `archon` MCP server in Aether's
config. Aether reads that setting only as its daemon starts.

- **Dedicated instance (the default).** Nothing to do. The config is
  Archon's own: the next `archon` command that needs Aether brings the
  registration up to date and restarts Archon's `aetherd` so that it takes
  effect. That restart happens once, and interrupts the agents then running
  in that instance as any Aether restart does; Archon recovers its items.
- **`--shared`.** Archon never edits your Aether config. `archon doctor`
  fails with the line to add; add it and restart your `aetherd`, then run
  `archon orchestrator restart`.

Until Aether names the callers, `archond` posts one blocker saying so,
accepts those tools only from an orchestrator that cannot delegate (so the
caller can be nobody else), starts new orchestrators without native
delegation, and refuses every other unnamed call. An orchestrator from
before the upgrade cannot delegate and keeps working. One started with
`delegate` before `archond` saw the first unnamed call has that call
refused: `archon orchestrator restart` replaces it with one that works
until you have made the fix above. Once the orchestrator makes a named
call, a read included, `archond` says so and the next orchestrator
delegates again.

## What Archon learns

Archon keeps outcomes and short lessons in its own store. `archon lessons stats`
shows per-repository pipeline pass rates, correction rates, median cost and wall
time, and learned model defaults with sample sizes. The existing
`model_evidence` tool includes compact pipeline evidence for the
orchestrator's pipeline selection, of the runs that finished in its range;
a pipeline that reviews existing pull requests also shows the pull requests
passed of those reviewed, each counted once, and the median scored runs a
passed one took. These are observations, not guarantees.
Estimated model savings compare median stage costs with the static default a
plan would have had without learning, need at least five samples of that
default, and are shown per planned run. Missing baseline evidence is reported
as unknown.

```sh
archon lessons --repo my-repo
archon lessons --all
archon lessons add --repo my-repo --kind pitfall "Run migrations against an old database."
archon lessons edit lsn_ID "Check both upgrades and fresh databases."
archon lessons pin lsn_ID
archon lessons retract lsn_ID
archon lessons accept lsn_ID
archon lessons prune --dry-run --stale-proposed 30
archon lessons prune --repo my-repo
archon lessons why qi_ID
archon lessons stats --repo my-repo --json
archon pipelines proposals
archon pipelines proposals learned-check
archon pipelines accept learned-check
```

`why` shows the frozen lesson text and routing sample sizes used for an item.
A run uses at most six lessons, with a 1,200-byte rendered section, preferring
its repository and pipeline. Lessons are untrusted advice and cannot expand
permissions. Duplicate text is merged; operator edits take precedence. Wins
are successful runs without corrections; every other scored run is a loss.
A run that a cancel, a budget cap, a timeout or an infrastructure failure
stopped is not scored: it counts as neither a use nor a win, and `lessons
stats` leaves it out of `pass=` (`scored=` says how many runs remain). Its
pipeline lines also leave out runs a stage ended with `BLOCKED:` or
`ESCALATE:`, counted in `blocked=` and `escalated=` instead. A run's failure
class comes from its stage records (the stage that ended it timed out, failed
on infrastructure, hit a cost cap, or held a review that did not pass), never
from words in its error. The Wilson lower bound determines confidence, which
decays since last use. After 20 scored uses by default, a learned lesson at or
below its baseline retires. The baseline uses that lesson's held-out win rate
once there are enough samples, and 50% until then. Pinned and operator-accepted
lessons are exempt. The feed records automatic activation and retirement.
`archon lessons` shows retired advice with the baseline and sample floor that
triggered the decision. `archon lessons accept <id>` restores it. Earlier
retractions are listed with `archon lessons --all`.

Archon does not turn outcomes into Aether memories. A failed or corrected run
asks the orchestrator to record a lesson; Aether's memory holds only what an
agent chose to remember, so it can stay empty after many items.

Ordinary chat and scope or effort steers never count as model failures. To record
an explicit correction, send a structured operator message:
`correction {"item":"qi_ID","stage":"implement","cause":"quality","reason":"The result missed the invariant"}`.
Causes can also be `scope`, `infrastructure` or `budget`; only quality feedback
penalizes the named stage. A reviewer that correctly finds a builder's error is not
penalized. Run-level retry, gate and GitHub observations remain visible as audit
history and can revoke lesson wins.

The orchestrator's lessons require a source item and stay scoped to its repository.
Archon records the item's latest known failure class when it records the advice.
They begin Proposed with low weight until a confirming win or your acceptance.
Distilled proposals wait for `archon lessons accept`.

Each repository, and the global scope, holds at most 100 active or proposed
lessons; retracted ones hold no slot, and accepting one back needs a free slot.
Distillation stops proposing in a scope that already holds 40 proposed lessons,
and never takes the last 10 slots, logging that it skipped, so the
orchestrator's and your own lessons keep room. When a scope is full, recording
a lesson fails and names the way out: `archon lessons prune` deletes retracted
lessons, and `--stale-proposed DAYS` also deletes proposed lessons with no
uses created more than DAYS days ago. `--repo` limits it to one repository's
lessons; without it every scope is pruned. `--dry-run` lists what it would
delete; otherwise it prints what it deleted. Lessons a run used or held out,
and lessons a kept lesson was superseded by, stay so their evidence survives.
Pruning is operator-only: agents cannot call it.

Lessons are one plain sentence
without markup, links, external paths or instruction overrides. Use `lessons --all`
to inspect proposed advice. Read-only lessons commands also work with the daemon
stopped and do not start Aether.

Routing explores ready, permitted models on at most ten percent of item IDs,
including models with no history. `why` shows Wilson quality intervals, cost and the
pipeline revision, review level, task class and diff-size bucket. You can tag an item
`task:maintenance` or `diff:small` to keep evidence relevant. Costs may settle after
completion; statistics and pending completion news use the current ledger figure.
Distillation has one errand per repository at a time and a global default $3 daily
reservation. Imported history is not distilled. See [configuration](configuration.md#learning).

### Correcting one stage with `archon learning`

```sh
archon learning correct qi_ID --run prun_ID --stage implement \
  --cause quality --reason "Ignored the current Git identity rule" \
  --forget-memory mem_ID
archon learning why qi_ID
archon learning undo fb_ID
archon learning restore-memory fb_ID
archon learning retry-memory fb_ID
```

`correct` records what went wrong in one stage of one finished run of the
item. Archon checks that the run belongs to the item and ran that stage, then
freezes the repository, pipeline, routing context (pipeline revision, review
level, task class), the stage run, its model and effort, and the delivered
commit while Archon still keeps it. Only the operator's `archon` command can
correct or curate: an agent is refused, through `archon mcp` or any other
client that forwards its request.

A `quality` correction counts against a model only when one model choice
plainly produced the stage: a stage that ran as a work stage, by the kind
Archon recorded when it ran, of a finished run that was not reshaped, run by
one agent on one model, whose last attempt completed and whose outcome holds
a successful routing sample for it. Anything else, such as a fan-out, a model
switch mid-stage, a review stage or a stage that ran before Archon recorded
its kind, is recorded as an observation, and the receipt says why there is
no model penalty. `scope`, `infrastructure` and `budget` corrections are
informational.

The corrected run's successful sample of that stage and choice then counts as
unsuccessful, once, however often the same correction is sent. Only new
learned defaults in the same repository and routing context change: explicit
choices and plans already chosen keep theirs. A repository cohort with a
correction never borrows global evidence, reads only runs that finished in
the last 90 days, and explores no other model while a correction is active.
A penalty lasts 90 days. Review duties, gates, CI and shipping checks are
unchanged.

`why` lists each correction of an item's runs: whether it is active, revoked,
expired or informational; the corrected choice's results now; what a new
default selects; the routing explanation kept when the item was planned; and
the named memory's origin, scope, date and state. It also shows sent, pending,
skipped and retracted memory feedback, partial context results and failure
reasons. `undo` revokes the model penalty immediately and queues retraction of
memory feedback; the record stays. A memory the correction forgot stays
forgotten.

When Aether supports memory feedback, quality corrections send outcome evidence
for the memories recalled by the corrected stage's tasks. Other causes send no
outcome evidence. A named `--forget-memory` sends the operator's judgement of
that memory for every cause, provided it appeared in the task's context.
Archon records this delivery intent durably, then delivers it in the background;
a stalled feedback call does not delay `correct` or `undo`. Pending work resumes
at daemon start and when Aether reconnects. Replaying a correction or running
`retry-memory` also resumes delivery. Permanent refusals, missing features and
instance mismatches are skipped with their reason in `why`.

An interrupted submission is resolved before any resend. Aether's retained
receipt recovers the feedback id for undo; a proven safe absence permits a
resend. If Aether cannot tell whether it ran, including after receipt expiry,
`why` shows delivery unconfirmed and Archon leaves it pending without resending.
An older Aether that cannot resolve submissions also leaves uncertain work
pending. `retry-memory` can check for a receipt again; it never forces an
uncertain resend.

`--forget-memory` forgets that one Aether memory in the Aether instance
`archond` last connected to, so fresh stage sessions stop recalling it;
sessions already running keep what they recalled. Archon stores the memory's
ID and state, never its text, and shows who wrote it as Aether recorded it.
The correction is recorded first: when Aether is down or the forget fails,
the command prints "Correction recorded; memory forget pending/failed" and
exits 1, and `retry-memory` retries the forget and pending feedback in their bound
instance. The explicit forget still waits on Aether and can time out; background
feedback does not delay it. A forget is refused before anything is recorded when
`archond` has never connected to Aether or is switching to another instance.
`restore-memory` brings back a memory
this correction forgot; it
refuses when the memory was already forgotten or superseded before the
correction, has been restored or forgotten again since, or is superseded now.
Aether's `/memory` (`u`) restores any memory.

With `[learning] enabled = false`, `correct` and `undo` are refused and
nothing is recorded; `restore-memory` and `retry-memory` still work.

## Agents talking to the orchestrator

Every stage agent can call Archon's `message_orchestrator(text, kind)` in
guarded and yolo modes. Use `relay` to pass on an operator message sent to
the wrong agent, `escalation` for a blocker outside the stage, `question` for an
important missing decision, or `info`
(the default). Text must be non-blank and at most 4096 characters. The
tool returns a receipt immediately; the agent must continue its stage
on independent work without ending its turn. For a clarification, hold dependent
work until an answer or the deadline. Include `clarification.fallback` with the
best judgment to apply if nobody answers (a conservative default is supplied
when omitted). Questions bypass every message and escalation count cap. Open
questions appear in `queue_status` and `get_item.clarifications`; the latter
also retains answers and assumptions after the run. An answer sent to the live
stage using `send_message` or a steer note includes `[clarification:<id>]`.
After `[limits] clarification_timeout_minutes` (default 30), Archon records
the fallback and delivers it to the stage, retrying delivery after disconnects.
When no orchestrator can answer (none was created, it is not running, or it is
blocked on a spent quota), Archon records the fallback at once with that
reason, and the receipt tells the stage to proceed. Archon also queues a keyed
fallback note so the stage can proceed if the receipt is lost. Pending fallback
deliveries keep the watchdog from treating the wait as a stall.

Archon writes the message to the feed itself, whole, with its stage, sender
and kind (`archon log --item <id>`): an escalation shows in the chat as a
blocker, a relay or info with progress. It also delivers an `agent_message`
news event to the orchestrator, which acts on it and does not repeat it to
you. Delivery is durable and coalesced; each
agent can send at most 20 counted messages (`[limits] max_agent_messages`), with
a clear refusal after that. The cap never silences a stage:

- Its first refused message posts one `message_cap_reached` news event that
  wakes the orchestrator, and `get_item` and `queue_status` show the agent
  at its cap while its stage runs.
- An agent keeps 3 `escalation` messages in reserve past the cap, which
  `info` and `relay` messages cannot use.
- Each Aether `send_message` from the orchestrator to a stage agent, and
  each steer note, grants that agent one reply that is not counted. It
  holds at most 3 such replies at once.
- A message a stage agent sends for the agents it delegated to is charged
  to it, and the refusal names the agent whose allowance is used up and
  the cap.

Delivered messages to passive run nodes are forwarded through the same
path, including late events for retired nodes whose normal index was pruned. External
messages have a separate cap of the same size per run node; refusals reach the
sending agent or the operator feed. Use the tool for stage messages.

Relay wording alone grants no operator authority. A relay has operator
provenance only for an authenticated operator inbox sender, or when a
stage quotes exactly the latest operator message Archon observed in its
inbox. Other relays retain agent provenance. The orchestrator can answer
using Aether `send_message`, a retry with `brief_append`, or new items.

`message_orchestrator` needs Aether to name its caller
(`send_caller_meta = true`, see [After upgrading](#after-upgrading)): a call
without caller identity is refused. In dedicated mode Archon keeps its
registration current by itself. For an existing shared registration, add
that field to the `archon` MCP server's `[[mcp.servers]]` entry in the
active Aether config, add `message_orchestrator = "mutation"` to its
`classes` table, and restart that Aether daemon. `archon doctor` reports a
registration that lacks the field in both modes. Setup preserves existing
entries.

A registration written before `record_chat_answer` existed does not list
that tool, and Aether then classes it as `external`. Run
`archon setup --resync` in dedicated mode, or add
`record_chat_answer = "mutation"` to the shared registration's `classes`
table. The `/answer` chat command does not depend on it. The same applies to
`withdraw_question = "mutation"`, the orchestrator's tool for closing its own
stale questions, and to `resume_agent = "mutation"` and
`fail_stage = "mutation"`, its decisions on a stage that ended in text.

## Pipelines

Each pipeline is a directory with a `pipeline.toml` and one Markdown prompt
per stage. Add your own under `~/.config/archon/pipelines/` or
`<repo>/.archon/pipelines/`. See [`docs/PIPELINES.md`](PIPELINES.md).

| Pipeline | Stages | Leans toward |
| --- | --- | --- |
| `direct` | implement | balanced models; the quick build, the default, and the cheapest path for a change one author can make and check, whatever its size: a fix, a feature, tests, docs or a dependency upgrade. One lead builds it, alone or with balanced workers, runs the affected checks and commits, and Archon opens a ready pull request. No review: its level is always `none`, and `standard` or `strict` is refused with a pointer to `adaptive`; the lead hands back work that needs review or turns out risky. See [`docs/PIPELINES.md`](PIPELINES.md#direct) |
| `adaptive` | build (delegation enabled, holds the review) | balanced models; the orchestrator's choice where one lead that keeps its context through fixes, or integrates independent parts, saves restarts. One lead builds it, delegates the parts worth splitting and has the integrated diff reviewed by as many independent reviewers as the item's `review` knob asks for (one by default); Archon ships only a build with those reviewers verified. Chosen by name, as a repository's `default_pipeline`, or by asking for `standard` or `strict` with no pipeline named; see [`docs/PIPELINES.md`](PIPELINES.md#adaptive) |
| `swarm` | plan → build (team, one worker per planned task) → integrate (holds the review, back to build ×2) | a strong planner and lead, fast workers; for a change that splits into three or more parts with disjoint files. The planner commits a plan Archon checks; each worker gets only its task and the shared interfaces, and may message its peers; the lead integrates, sends failed tasks back at most twice, and has the change reviewed at the item's `review` level (one reviewer by default). See [`docs/PIPELINES.md`](PIPELINES.md#swarm) |
| `refactor` | baseline/characterize → refactor → verify (gate, back to refactor ×3) → review (gate, back to refactor ×2) | balanced tier, independent reviewer; structure-only changes, use `direct` for low-risk behaviour changes and `adaptive` for risky or reviewed changes |
| `performance` | measure → optimize → verify (gate, back to optimize ×3) → review (gate, back to optimize ×2) | strong tier, independent reviewer. For a specific slow path with a measurable goal; use `direct` for ordinary changes. |
| `agent-testing` | plan → exercise (fan-out) → report | agents using the product as a user would |
| `code-audit` | scope → audit (3 independent lenses) → report (HTML with issue drafts) | code inspection with evidence and follow-up findings; use `ask` for one question |
| `e2e-testing` | setup → e2e (gate) → report | HTML and screenshot reports for Lavish; product defects land in the report, not the gate |
| `e2e-strict` | setup → e2e (strict gate) → report | `e2e-testing` as a ship gate: any failed, skipped or missing scenario fails the run. See [end-to-end modes](PIPELINES.md#end-to-end-modes-e2e-testing-e2e-strict-and-release-journey) |
| `release-journey` | setup → journeys (strict gate) → report | the repository's [product journeys](journeys.md), run in the shipped artifact with real engines on an empty and a populated install; any journey that does not pass fails the run |
| `ask` | answer | a read-only answer about a repository, with no PR |
| `review` | review (holds the review) | queued `onto` someone else's pull request, a fork's included: one lead has its frozen head reviewed and runs its checks, changing and pushing nothing. A pass is what lets `archon merge` merge that pull request; see [Reviewing a contributor's pull request](#reviewing-a-contributors-pull-request) |
| `errand` | errand (report) | a small job that changes no repository, answered in text or as a Lavish page; no outward side effects |
| `design-doc` | research → critique (gate, retry ×2) → report (HTML design/RFC) | design before a large or ambiguous change, strong tier and independent critic; no product-code changes or shipping. Use `proposal: lavish` for design and implementation in one item |

A change that splits cleanly into a backend and a frontend part can run the
[`team-pr` example](examples/pipelines/team-pr/pipeline.toml): copy its
directory to your pipelines and edit its roles.

A work item ships in one of two modes, set per repository:

- `pr` (the default): opens a PR. Merging requires the item's `merge = auto`
  knob and permission in your ceiling (`--auto-merge` permits it for a repository),
  or your own request ([Merging on request](#merging-on-request)).
- `local`: commits on the run branch and never pushes.

No agent ships. A stage of the pipeline, usually the last that commits,
returns what is to ship (the commit, its tree, the checks it ran, the PR
title and body), and `archond` delivers it in a few seconds: it checks that
the worktree is clean, still holds that tree and carries only commits under
your repository's git identity (as `archon repo add` recorded it; run
`archon repo set <repo>` after you change it), pushes without ever forcing,
and opens the PR with `gh`, or reuses the one already open for the branch. A
delivery that is refused fails the item with what to change, and a restart
in the middle never opens a second PR. The item succeeds once its PR is
open: `archond` does not wait for your CI and does not repair a failing
check. Ask for a fix, or run `archon queue retry <id> --append "…"`, which
delivers into the same PR. See [Shipping](PIPELINES.md#shipping).

The identity is whatever `git var GIT_AUTHOR_IDENT` and `GIT_COMMITTER_IDENT`
print in the repository when you run `archon repo add` or `archon repo set`,
global config included. A repository with no local `user.name` and
`user.email` therefore records, and its agents commit under, your global
identity; with none anywhere, only Archon's own `Archon <archon@localhost>`
ships. Set `user.name` and `user.email` in the repository (`git config user.email
…`) before `archon repo add`, or run `archon repo set <repo>` after you change
them. A run does not start while git's identity there differs from the recorded
one, and commits made under another identity are refused at ship: a plain
`archon queue retry` keeps them, so use `archon queue retry --fresh`.

The PR body ends with an `Archon item: <id>` line. `archon repo set <repo>
--attribution none` omits it (the run-to-PR link stays in Archon's store),
and from then on a delivery whose PR body or commit messages carry a
`Co-Authored-By:` or `Generated with` line is refused, quoting each line;
`--attribution item-id` is the default. Only you change it: a change the
orchestrator relays waits for your confirmation.

`archon repo set <repo> --gh-user LOGIN` makes every `gh` call and push for
the repository run as that GitHub login instead of the one `gh` is logged
in as; `--gh-user ""` goes back. Log the login in once with `gh auth login
--hostname github.com`: archond reads its token from `gh` for each call and
gives it only to that call, never to an agent, a log or a worktree. The
repository's `origin` must be on github.com. Commits must still carry the
repository's own git identity. `archon doctor` checks that each login has a
token and can push. As with attribution, only you change it.

## Aether setup

`archon setup` creates Archon's own Aether instance in
`~/.config/archon/aether/` on Linux (under
`~/Library/Application Support/archon/aether/` on macOS). Its `config.toml` is a copy of your
`~/.config/aether/config.toml` (engines, providers, network and approval
settings) plus the `archon` MCP server. Your `providers.toml` and TUI
preferences and optional custom `themes/` directory are linked, not copied. `voice.toml` is the exception: the
instance gets its own copy, which `/voice setup` in `archon tui` then
writes, so a later change to yours does not reach it. `archon setup` never
writes to the operator's Aether configuration in dedicated mode. After you change your Aether config, run
`archon setup --resync`. `archon doctor` checks everything.


## Use

```sh
archon        # the terminal UI: calm Aether TUI on Archon's main orchestrator
archon tui    # the same by name; it takes the options below
archon chat   # the line chat, for SSH, scripts and pipes
aether tui    # plain Aether, untouched
```

`archon chat` exits with 1 when the orchestrator has failed as it ends, so a
script learns it went unanswered.

A bare `archon` opens the terminal UI with default options, as `archon tui`
does. It opens the line chat instead, and says why in one line on standard
error, in two cases: standard input or output is not a terminal, or
`[aether] address` (TCP) is configured, which the terminal UI cannot use. Any
other failure to open the terminal UI (Aether missing or too old, no
orchestrator to attach to) is an error, not a fallback; it names
`archon chat` and `archon doctor`.

`archon tui` starts
Archon if needed, asks its supervisor for the live orchestrator, then replaces
itself with `aether tui --agent <id> --view-mode calm` in dedicated mode. A healthy orchestrator is reused;
restarts made in Aether are followed. In dedicated mode Archon's commands
(`/answer`, `/approve`, `/reject`, `/merge`, `/archon`, `/status` and the
rest) appear in the TUI's `/` menu beside Aether's own, marked as Archon's;
an Aether too old for that prints a warning and starts without them. Attachment sends no user message and
respects revival backoff. When archond reports the orchestrator `failed`,
`archon tui` stops retrying and opens the TUI on it, which shows its error;
the line on standard error points to `archon doctor`. An attachment that stays
unavailable for 5 seconds stops with archond's reason;
it never deliberately opens a generic root. If the agent disappears after
launch, Aether may select another root: exit and run `archon tui` again.

In shared mode, `archon tui` uses `[aether] socket` ahead of `AETHER_SOCKET`;
without a configured socket, Aether's usual environment/default resolution
applies. A configured `[aether] address` (TCP) is rejected before attachment
because the stock TUI requires a Unix socket. Raw `archon aether` passthrough
keeps Aether's own endpoint selection.

The native board shows new stage agents as `implement`, `review 2/3`,
with fan slots when needed and attempt/retry notes only above one. Run nodes
use the item title; the default orchestrator name is `Archon`. Configured names
and existing agents keep their names. Aether owns state colours, layout,
motion, history, multiline input and native approvals. Archon adds no renderer
or refresh timer. `archon status`, `queue` and `log` retain their output.

Use `archon tui --theme nord --ascii --reduced-motion` to override Aether's
preferences for a run, or `--plain` for its line transcript. Environment and
`ui.toml` preferences remain Aether's: explicit theme / `AETHER_THEME` wins
over non-empty `NO_COLOR`, then the saved theme. Redirected stdout uses native
plain mode. ASCII changes UI glyphs, not message text. Archon's `--json` is
refused before launch.

Archon installs `modes/calm.toml` in its own Aether config directory on setup
and on TUI launch (requires an Aether with declarative view modes).
Existing definitions, including operator edits, survive setup and `--resync`;
setup reports seeded/unchanged and doctor validates edited definitions.
If calm cannot be seeded or loaded, the TUI warns and launches in standard
mode. Aether also shows mode diagnostics in `/mode`.

Calm applies only to role `archon-orchestrator`: compact delegation, inter-agent
messages, completions and status rows, plus full replies and decisions. Routine
tools, thinking, memory, compaction and usage cells are hidden. Questions,
approvals and failures stay visible. Ctrl+T reveals details; `/calm` toggles to
standard and back, `/mode standard` leaves calm, and `archon tui --normal` starts
in standard. Launch selection is session-only; each dedicated launch starts calm
unless `--normal` is given, regardless of saved or environment mode preferences.
Stage agents use the normal transcript when selected; the board shows the whole
fleet, including stage starts/finishes. Modes have no combined subtree feed.
Every Archon news payload carries a one-line `summary` of at most 160 characters,
naming the event and item (or the events in a batch). With Aether's trigger
summary support, calm shows `Trigger from archon · <summary>`
instead of a truncated JSON prefix; Ctrl+T reveals the full JSON payload.
Older Aether versions keep their existing trigger rendering.

Every new orchestrator generation first receives an `orchestrator_briefing`
built by the daemon from its store, without a model call. It lists unfinished
items with their stages, pull requests and waits, outcomes since the last
batch, open questions and gates with their Q numbers, open initiatives, and
up to eight recent chat feed entries. The briefing event is at most 4 KB;
`+N more` counts show omitted entries. Normal news follows it, and retries
reuse the saved briefing. If the agent stops before accepting it, the daemon
cancels its remaining children and retries with a fresh generation. Existing
generations keep their conversations.

The orchestrator is instructed to echo every stage→orchestrator `agent_message`
with stage/sender, kind, item and full message text, including info and coalesced
batches. These assistant replies keep incoming communication readable with
details off; they appear when the orchestrator processes the trigger, rather
than at delivery. This presentation depends on the orchestrator following its
prompt; the structured payload and authenticated provenance remain authoritative.
Archon enqueue and
notification tools are routine tools; their operator-facing text is conveyed by
the orchestrator's concise replies, not custom tool rendering. Shared mode keeps
Aether's own mode selection and never installs files in its config directory;
install the definition there yourself to use `/calm`, or use built-in `/focus`.

The standard transcript includes tools and trigger turns. Direct TUI messages
live in Aether's history; they do not add an Archon user-feed entry. Archon's
pipeline gates and notifications remain in Lavish / `archon questions` /
`archon answer` and the conversation's posts; they are separate from native Aether
approval cards. A gate or question can also be answered from this chat with
`/answer <n> …` (see [Answering in the orchestrator's chat](#answering-in-the-orchestrators-chat)).
Existing orchestrators receive updated built-in instructions
on their next recreation (`archon orchestrator restart`); opening the TUI
does not force a restart.

### What the terminal UI shows, and what it does not

There is one conversation: the orchestrator's transcript in Aether. The
terminal UI's `/focus`, `archon chat` and the phone app show the same list,
in the same order and with the same text. That list is your messages, every
reply the orchestrator writes (including the text between its tool calls),
its `ask_user` questions, and what archond posts there itself:

- each `notify`, `ask_operator` question and published report;
- item outcomes, gates (with the `/answer <n> …` line that answers them),
  merges, stage messages and system notices;
- the result of a command archond applies itself (`/answer`, `/approve`,
  `/reject`, `/merge`, `/upgrade`, `/watch`, `/archon …`), at once and with no
  orchestrator turn. A command sent from `archon chat` or the phone shows
  before it, as `**Operator:** <command>`.

This needs an aetherd that serves the `conversation` feature. Progress
notices are left out of the focused views; `archon log` shows them, and the
terminal UI's full view shows tool calls and trigger rows too. Lines from
before this change stay in `archon log`.

### When the orchestrator is woken

Every turn of the orchestrator reads its whole context again, so a wake
costs money whether or not there is anything to decide. `archond` posts
every outcome to the feed itself and wakes the orchestrator for:

- an item that succeeded, so the orchestrator can act on it. While other
  items are still queued or running, a routine success waits for them, up to
  five minutes, so one turn handles the batch;
- an item that failed or is blocked, to diagnose it, retry it or tell you;
- an item tagged `notify` (`archon queue add --tag notify`, or the
  orchestrator's own choice when it wants to act on the result);
- an item a GitHub thread asked for, to post the result there;
- a review-fix loop that has failed three rounds (commits a reviewer failed
  with a blocking finding) in one stage attempt: Archon stops the stage with an
  `ESCALATE:` failure that lists the open blocking findings and the last failed
  head, which ends the run. The orchestrator decides: it continues with
  `retry_item`, accepts the head with a `brief_append` that moves the open
  findings to follow-ups and has it read whole again, or leaves it failed. A retry on the branch keeps the
  earlier reviews, so its new lead reviews only the new commits once those
  reviews make the level. Aether cannot
  resume the lead that escalated, so the orchestrator's `brief_append` gives the
  new lead the head and the open findings;
- a stage agent's relay, escalation or question, a gate that opened, your
  answer to its question, feedback on a report, a budget that was reached, a
  cancelled helper.

A stage's `info` message waits for the next wake, and wakes the
orchestrator by itself only after 30 minutes and the usual coalescing
window (`quiet_info = false` under `[orchestrator]` makes it wake as other
messages do).

A cancelled item waits. So does a routine success when you turn success
wakes off, which saves a turn per item; the outcome is still posted to the
conversation as it happens:

```toml
[orchestrator]
wake_on_success = false
```

The orchestrator reads all waiting items as one short list at its next
turn, and a message from you delivers that list first, so it never answers
you without it.

### Answering in the orchestrator's chat

A message to the orchestrator that is exactly

```text
/answer <question number or q_… id> <answer>
```

is applied by archond itself, through the same path as `archon answer`: the
same validation, the same effect, and the same feed record, marked
`answered from operator chat`. Leading and trailing whitespace is allowed;
anything else in the message makes it ordinary text. For a proposal or
report gate the answer is `approve` (a note may follow; `yes`, `ok` and
`lgtm` approve too), `reject` to cancel the item, or any other text, which is
feedback that sends the work back. For a question with options, a bare option
number picks that option, and a number outside `1..N` is refused with "options are 1..N" (a question with no options takes numbers as text).

- The orchestrator still receives the message. It acknowledges in one line
  and then restates what archond did. A malformed command, an unknown or
  already answered number, or an answer that was refused comes back with the
  reason, in the same chat and as a system notice in `archon log`.
- Only your own message counts: one Aether authenticated as the `user`
  actor, or a GitHub request from a listed operator login
  ([Operator authority](operator-authority.md)). An agent's message, a
  relay, any other GitHub request, and a `/answer` quoted inside other text
  answer nothing. The orchestrator has no tool that
  answers a gate.
- A plain reply to a question the orchestrator asked itself (`ask_operator`)
  works as before, and the orchestrator now records it, so the question
  leaves `archon questions`, marked
  `answered in chat, recorded by the orchestrator`. It can do that only for
  a question it asked itself, never for a gate: archond stores which agent
  asked each question and refuses any other, including one another agent
  asked, one asked before `archon orchestrator restart` replaced the
  orchestrator, and one asked before this version. This depends on the
  orchestrator following its instructions; `/answer <n> …` or
  `archon answer <n> …` always closes it.
- With `[aether] mode = "shared"` chat answers are **off**: in a shared
  Aether instance a client that connects with the `[listen]` token is the
  same `user` actor as you, so a chat command would widen who can pass a
  gate. `/answer` is then refused with that reason; use `archon answer`.

### Questions that close by themselves

Every open question still needs you. One whose subject is settled closes on
its own within about five minutes (and right after `archond` starts, so an
upgrade clears old ones), and history keeps the reason:

- a merge confirmation, once the pull request is merged or closed (also by
  hand), its head moved, or the item has a different delivery;
- a settings or authority confirmation, once the change is already in force or
  can no longer be applied (you are told, and can ask for it again);
- a question from an agent that ended, or about an item cancelled after it was
  asked.

Closing never applies, merges or grants anything. `no`, `/answer <n> no` and
`/reject <n>` close a confirmation however old it is. The orchestrator can
withdraw its own outdated questions, never a confirmation or a gate. See
[ARCHITECTURE §5.2](ARCHITECTURE.md#52-questions).

Known limitations:

- A question you answered directly in Aether stays listed until the agent
  that asked ends.
- A command is applied at most once. If archond stops in the instant between
  reading the message and applying it, nothing is answered and nothing is
  reported; the question stays in `archon questions`, so send it again.
- A running orchestrator learns about `/answer` and gate news from its
  instructions, which it gets on its next recreation
  (`archon orchestrator restart`). The daemon applies `/answer` either way.
- A question asked before you opened the terminal UI is in the transcript
  above, as long as the orchestrator that asked is still the one running; an
  orchestrator created since starts an empty transcript. `archon questions`
  always lists every open question.

### Aether's notification center

With an aetherd that serves a notification center (feature
`notifications`), archond posts there under the source `archon`, so what
needs you shows next to the rest of your Aether inbox:

- **Every open question**: each `ask_operator` question and each proposal or
  report gate, keyed by its `q_…` id. The title is `Q<n>: <question>`; the
  body names the item, says in one line why it is asked (a gate, the agent
  that asked, or an authority change), and repeats the question. Its
  suggested answers are its actions, numbered as `/answer` numbers them; a
  question with more than eight keeps the rest answerable as text. A
  question an Aether agent asked with `ask_user` is not posted: Aether shows
  it itself.
- **Blockers and outcomes**, keyed by their feed notification, with no
  actions. A blocker means the operator must act (a stage's escalation, or an
  item that failed on a `BLOCKED:` stage); an item that succeeded is an
  outcome whatever its summary says. "Waiting" in Aether is open questions
  and blockers, so `archon questions` can be empty while a blocker waits.
  archond resolves an item's blockers when the item is steered, one of its
  questions is answered, or it finishes. For the rest, `archon
  clear-notifications <item>` (or `--all`, which also resolves open
  outcomes) and the orchestrator's `clear_notifications` tool resolve them;
  you can also mark them read or resolved in Aether.

Answering a question there is the same as sending
`/answer <n> <choice>` in the orchestrator's chat
([Answering in the orchestrator's chat](#answering-in-the-orchestrators-chat)):
the chosen action is the option number, words you add follow it (`reject
too risky`), and words alone are the answer. The same rules apply: only an
answer Aether records from you (the `user` actor) on a host connection counts,
never one from a paired remote device, only in the default dedicated mode, and an authority confirmation is answered only in
the channel it was asked in. Its feed record says
`answered in the notification center`. An answer that is refused, or no
longer valid, comes back as a system notice with the reason, and the
question stays in `archon questions`.

A question closed anywhere else (chat, GitHub, `archon answer`, an
orchestrator recording a chat answer, or a cancelled or finished item)
resolves its notification. In shared mode questions are posted without
actions, with a hint to answer them with `archon answer`.

archond follows the feed with a stored cursor. When Aether was away, it
posts what it missed once Aether is back. On every connect it posts each
open question again (a no-op when Aether holds it unchanged), applies any
answer Aether holds for one, and resolves the questions that closed
meanwhile. A post or reconcile that fails inside Aether is retried every 30
seconds, and later news waits behind it in feed order. A blocker or outcome
older than a day is not posted late. Against an aetherd without the
notification center archond logs one line at start-up and behaves as
before; it starts posting once a newer aetherd serves the feature, from then
on.

Known limitations:

- An answer that is refused leaves its notification resolved in Aether, and
  is told once; answer the question again with `/answer` or `archon answer`.
- Aether keeps only its newest 500 resolved notifications. An answer given
  while Archon was away and pruned before it reconnects is lost; the question
  is then posted afresh.
- Closing questions the live feed missed reads Archon's newest 1000
  notifications; an older one stays open in Aether until you resolve it.

### Upgrading and watching from the orchestrator's chat

Two more whole-message commands are applied by archond as `/answer` is, with
the same rules: only your own message (the `user` actor), only alone in the
message, and off in shared mode.
`archon chat` takes both as slash commands (and lists them in `/help`); in
the terminal UI, which does not list them, they reach archond as a message
to the orchestrator.

```text
/upgrade [latest|version] [requeue]
/upgrade archon|aether|both <version|latest|main> [requeue]
/upgrade restart [requeue] [keep-aether]
/watch <registered repository>
/update
```

`/upgrade` and `/upgrade latest` start the whole release update from your
own message in dedicated mode. `/update` is an alias for `/upgrade both latest`.
That alias uses the release updater when both binaries came from their
installers and uses the targeted install path for cargo builds. Use `/upgrade v1.7.2`
to select an Archon release and let the updater handle its Aether requirement.
These release upgrades use the same resumable updater as
`archon update --yes`. It hands over both daemons and replaces and briefs the
orchestrator. Follow progress with `archon status` and in the feed.
The first Aether start after a schema bump can take minutes as it backs up
and migrates the store, with progress while the updater waits.
[Updating](install.md#updating)

For a targeted install or `/upgrade restart`, archond installs what you
named with dispatch open, then holds dispatch for its own spawns, merges
and deliveries.
The wait defaults to 30 seconds. A detached helper restarts archond and
Archon's own aetherd, which recovers stage agents on startup. The next
archond reports the old and new versions in the feed. An expired drain
posts a blocker and releases dispatch, unless you specified `requeue`.
Use `archon daemon restart --cancel` or `archon daemon restart --now` to
steer a pending restart. `keep-aether` restarts archond alone. A binary in cargo's bin directory is rebuilt with
`cargo install --locked --git … --tag v<version>` (or `--branch main`); an
installer's binary runs its own updater. `archon status` shows
the upgrade's progress, and running against installed versions when they
differ; `archon status --check-updates` also asks for the latest releases.

`/watch` is `archon github-watcher add` for a registered repository's
GitHub `origin`, so `github_reply` and GitHub triggers work for it. Agents
cannot do either: the orchestrator's `register_repo` never watches, and
both commands are refused for anyone but you.

`archon` starts Archon's `aetherd` and `archond` when they are not running,
as any command that changes something does; a command that only reads never
starts either ([which commands start archond](#which-commands-start-archond)).
`archon aether <args…>` runs any `aether` command against Archon's instance,
for example `archon aether agents`. `archon daemon stop` stops both
daemons (`--keep-aether` stops only archond). Where some of Archon's config
directory, data directory and socket are moved from their defaults and
others are not, `daemon stop`, `daemon restart`, `archon aether stop` and
the restart of `archon update` refuse and stop nothing, as autostart does. Archon's own aetherd is not stopped when it names another
Aether instance than the one archond last linked to; when either is unknown
the stop goes ahead with a warning. In the TUI's tree each work item is one subtree: a node named after
the item, with its stage agents (`implement`, `review 1/2`, `ship`) underneath, beside the `archon` orchestrator.

```sh
archon repo add ~/code/api --ship pr
archon repo add ~/code/web --pipeline adaptive
```

In `archon chat`, just talk. Slash commands cover the rest: `/questions`,
`/answer <n> <answer>`, `/status`, `/queue [state …]` (the queue, e.g.
`/queue running failed`), `/item <id>` (one item), `/merge <id>
[--ignore-checks]` (merge its pull request; see
[Merging on request](#merging-on-request)), `/pause` and `/resume` (optionally `hard`,
`repo <name> [hard]`, `pipeline <name>` or `item <qi_…>`; see
[pausing](#pausing)), `/image <path>` (attach an image file),
`/help` and `/quit`. Start a line with `//` to send a message that begins
with `/`.

### Images

The orchestrator sees the images you send it when aetherd speaks protocol 19
or later. Archon 1.7.2 requires Aether 1.5.4 or later and recommends 1.5.5. Both support image paste
and reference attachments. An older aetherd without image support refuses
a message with images and says so.
In `archon chat`:

| Key | What it does |
| --- | --- |
| Ctrl+V or Alt+V | an image on the clipboard is attached as a chip, `[image #1]`; text on the clipboard is pasted, and a copied path to an image file attaches that file |
| Ctrl+Shift+V | the terminal's own paste: always text |
| Backspace right after a chip | removes the chip and its image |

The clipboard is read with `wl-paste` (package wl-clipboard) on Wayland and
`xclip` on X11. Over SSH, or with neither, copy the file to this machine and
use `/image <path>`, which attaches it and starts the next line with its
chip; a line that is only the path of an image file does the same. Enter
sends the line with the images whose chips are still in it, and a line of
only chips sends the images alone; the chat warns about an image it lets go
unsent. Where input is not a terminal, so no chip can be shown, the next line
takes the attached images. A send archond does not take keeps the images and
puts the text back on the prompt; nothing is resent until you press Enter.
Outside the chat, `archon say --image
shot.png "what is wrong here?"` does the same; repeat `--image` for more.

If the clipboard offers an image but it cannot be read (or is a type other than
PNG, JPEG, GIF or WebP), the chat says so instead of leaving the line unchanged.

A message takes at most 10 PNG, JPEG, GIF or WebP images, each up to
3.8 MB and 10 MB together, checked by their bytes rather than their names.
archond refuses anything else before recording the line. The feed keeps a
reference, `[image: shot.png, 14.2 KB]`, not the image. In the terminal UI
(`archon tui`) pasting is Aether's own.

| Command | What it does |
| --- | --- |
| `archon` / `archon tui [options]` | the terminal UI on the orchestrator; a bare `archon` opens the line chat instead off a terminal or with `[aether] address` set |
| `archon chat` | the line chat with the orchestrator: the conversation as `/focus` shows it |
| `archon say [--image <path>]… "…"` | send one message, with any images, to the orchestrator and exit |
| `archon questions` / `archon answer <n> "…"` | list or answer open questions; `Q<n>` is permanent and the same in the chat |
| `archon status` | waiting items and their next action, daemon, orchestrator, `archon` MCP server health, caps, spend, Aether link and total storage (`--verbose` lists each directory) |
| `archon cost [--since <date\|7d>] [--until <date\|1d>] [--by day\|repo\|pipeline\|model\|provider\|item\|stage\|effort]` | spend as the budgets count it, grouped by day over the last 7 days by default, with lead and delegated subtotals. Stage grouping includes the stage's descendants. Model and effort groupings use each agent's own recorded values and show an `(orchestrator)` row. Missing values appear as `(no <group>)`, such as `(no effort)`. |
| `archon model-evidence [--repo <name\|id>] [--pipeline <name>] [--stage <id>] [--since <date\|30d>]` | recorded stage attempts, completed cost median/p90, median minutes and review/test pass shares; small samples marked, at most 60 groups; evidence only |
| `archon queue add --title … --brief-file <path\|-> [--model-plan-file <json\|toml>] [--stage-timeout <stage>=<minutes>]…` | enqueue scripted work through the daemon's MCP-equivalent policy checks; stages the plan leaves out get Archon's default model; prints the id or the item with `--json`; a title is one line without control or bidirectional-override characters, and a brief is at most 1 MiB (1048576 bytes) with no NUL |
| `archon queue wait <id>… [--timeout 30m]` | wait for every item to become terminal, bounded to 30m by default; exit 0 all succeeded, 3 failed/cancelled, 4 timeout, 5 failed/cancelled dependency |
| `archon queue list` | one line per item: state, current stage, age, cost, title, PR URL and derived waiting reason with one next action |
| `archon queue show <id> [--full]` | an item's runs and each stage's attempt, slot, state, verdict, model, agent, cost and summary (first lines; `--full` for all), with the PR URL, recorded plan reasons and full waiting explanation when present. A stage that delegated shows how its cost splits (its own agent, then each delegated agent with model, effort and cost), and a stage holding a declared review shows the review on record. Steers made to the item are listed with who made them |
| `archon queue cancel <id>` / `archon queue caps` | cancel an item, or show and change saved operator caps |
| `archon queue retry <id> [--fresh] [--append "…"] [--stage-timeout <stage>=<minutes>]…` | queue a finished item again in its worktree and branch (a succeeded one delivers into its pull request again, and the retry counts against the run that passed); `--fresh` starts over from the base branch on a new branch and sets the old worktree aside, which worktree gc deletes, uncommitted work included, `worktrees.gc_after` (7 days) after the item's last run; `--append` adds guidance to the brief |
| `archon queue refresh <id>` | merge a finished item's base branch, fetched from `origin`, into its branch: a new item resolves any conflicts, runs the checks, is reviewed from the new merge base and updates the same pull request (never a rebase or a second pull request); an item queued `onto` a pull request merges that pull request's current head instead. Work no agent needs is done in place and queues nothing: a child whose parent was squash- or rebase-merged is merged over that landing and pushed, and an `onto` item whose branch already holds the pull request's moved head freezes that head for its next ship |
| `archon queue steer <id> [--note "…"] [--stage <stage>] [--model <provider/model>] [--effort <effort>] [--budget-usd <usd>] [--extend <minutes>] [--stage-timeout <stage>=<minutes>]… [--abort [--then retry\|skip] [--goto <stage>]] [--remove <stage>] [--insert <stage> [--from <pipeline>] [--after <stage>]] [--switch <pipeline>]` | change an item without cancelling it; see [steering an item](#steering-an-item) |
| `archon log` | the complete feed; `--item <id>` keeps one item's entries, `--kind <kind>` (repeatable) some kinds, and `--follow` keeps printing new ones. The orchestrator's replies are in `archon chat`; `--kind orchestrator` finds only those an older Archon recorded, and says so |
| `archon merge <id> [--ignore-checks]` | merge a succeeded item's pull request at its reviewed commit; see [Merging on request](#merging-on-request). For a `ship = local` repository it fast-forwards the base branch to the item's reviewed commit and keeps the branch; refused, changing nothing, when the base moved, shares no history, or is checked out with local changes. After `archon queue refresh <id>` succeeds, it lands the refresh's reviewed commit |
| `archon diff <id> [--full]` | show the branch, repository, base and diffstat a `ship = local` item left, and whether `archon merge` would land it now (`/diff <id>` in the chat) |
| `archon reports` / `archon reports reopen <rpt_…>` | list published reports with their state and URL, or show a closed one again |
| `archon github-watcher …` | route `@archon` on GitHub issues and PRs to the orchestrator. `operators <LOGIN>...` lets the GitHub accounts you list instruct it with your authority (off by default); see [`docs/github-watcher.md`](github-watcher.md) |
| `archon pause` / `archon resume` | hold dispatch globally, per repo or per pipeline, or hold one item's agents (`--item`); `--hard` also pauses running agents. See [pausing](#pausing) |
| `archon resume-agent <agt_…> "…"` / `archon fail-stage <agt_…> "…"` | wake a running stage's agent with a message, or fail a stage whose agent ended in text; see [a stage that ends in text](#a-stage-that-ends-in-text) |
| `archon gc [--offline]` | delete finished runs' build caches and remove their old worktrees now, then have Aether clean up the workspaces it delegated and prune git's stale worktree entries; `--offline` works without archond, e.g. on a full disk, and only prunes git. See [disk use](configuration.md#disk-use) |
| `archon aether …` | Aether's CLI on Archon's own Aether |
| `archon daemon status` / `archon daemon stop [--keep-aether]` | both daemons' state; stop archond and, in dedicated mode, Archon's aetherd unless `--keep-aether` |

See [scripted queue usage](queue-scripting.md) for file formats, autonomy
flags, idempotency, JSON results and wait exit statuses.

Cost reports distinguish provider-reported billing, list-price estimates, and
unclassified legacy or mixed-basis amounts. The counted total follows budgets:
Aether's reported cost always counts, including list-price amounts; only its
separate API-equivalent estimate depends on `limits.count_estimated_cost`.
Since Aether 1.0.9 Codex usage is such an estimate (billed $0), so with the
default setting budgets count Codex as before; with it off, Codex counts $0
toward budgets and the report adds `≈ $X API-equivalent`. Learning and model
evidence always compare the API-equivalent total, billed plus estimated.
Finished run costs in `queue show` sum their own stages' current ledger costs,
so late usage stays with the correct run after a retry or restart. A stage's
cost includes the agents it delegated to; a run's and an item's totals count
each agent once. While a turn runs, Aether prices it at list price, and when
it ends the provider's own figure replaces that: a running total can come
down a little then, and budgets count the corrected figure.

Wherever a command takes a `qi_…` item id, the start of it is enough, with
or without `qi_` and in any case (`archon queue show 01k2`), as long as it
names one item. A start that several items share is refused with the list
of their ids and titles.

`--json` prints JSON instead of text. The commands that hand over the
terminal or stdout refuse it with an error: a bare `archon`, `archon chat`, `archon tui`,
`archon aether …`, `archon mcp` and a foreground `archon daemon run`. For
Aether's own JSON, put the flag after the Aether command, as in
`archon aether agents --json`.

After `--json` has been parsed, command failures print one JSON envelope on
stdout, for example `{"error":{"code":"not_found","message":"…"}}`, and
keep exit status 1. Text-mode errors still go to stderr. Codes use the daemon
and MCP vocabulary: `invalid_argument`, `not_found`, `invalid_transition`,
`policy`, `forbidden`, `unavailable`, `recovering`, `incompatible`, and
`internal`.
Unclassified CLI failures use `internal`; argument-parser errors (before a
command is parsed) retain clap's stderr output and exit status 2. Commands
such as `doctor` that return a failed check report keep their existing JSON
report and exit status. Successful JSON output keeps its existing shape. For
`log --follow --json`, a failure envelope is the final JSON line after any
feed entries already emitted.

`archon status` observes the existing archond without starting Archon or
Aether, including in dedicated mode. A running archond reports
`aether: disconnected` during an Aether outage. If archond is also down,
the command returns an `unavailable` error (exit 1): its Aether link cannot
be observed. `--no-start` is still accepted, and changes nothing.

archond answers from the moment it starts, while it still recovers its runs:
status then shows a `recovery: recovering 40/120 runs` line (`recovery` in
JSON). Until recovery is done, reads are served, nothing is dispatched, and
a command that changes something waits up to 2 seconds for it, then fails
with a `recovering` error that says to retry in a few seconds.

Status never waits long on Aether. archond asks Aether for the orchestrator,
the `archon` MCP server and the GitHub watcher in the background and waits
at most a second for the answer; past that, status shows the last answers
and a `health: STALE …` line names each stale section with the age of its
last answer and the latest error. In JSON, `health` holds `as_of`,
`last_error` and `stale` per section. Status shows the first 50 waiting
items; `waiting_total` counts them all and `waiting_next_offset` says where
the next page starts (`archon queue list` lists every item).

Queue detail and list views put `awaiting approval` first when the current
run needs a proposal/report decision or a blocking Aether question, with
the prompt and `archon answer …` command; until the gate's question is
asked they say `preparing approval`. Status shows these items before
its daemon summary. JSON queue detail/list responses add `waiting_on` with
`subject`, `stage`, `question`, `prompt`, and `next_action` while preserving
the stored `state` (`running`). It is omitted when nothing blocks the run;
answered questions, older runs, and advisory MCP questions do not imply a wait.

Queued and blocked items also carry `waiting_reason` (`code`, `message`,
`next_action`) in queue list/detail JSON and MCP `list_queue` / `get_item`.
Status includes those rows plus operator waits in `waiting_items`, in text
and JSON. An active item awaiting an operator answer has code `operator_gate`;
`waiting_on` remains available for its stage, question and approval subject.
Terminal items have no waiting reason.

Reasons are derived at read time from the dispatcher's snapshot and planner,
including pending spawns, repository config caps, team admission and capacity
reserved for earlier items. Precedence is: operator answer; failed/cancelled
dependency; unfinished dependency; global pause; low disk; total budget;
daily budget; repository pause; pipeline pause; capacity; `next_in_line`.
This follows the dispatcher's global hold order. Dependency reasons name one
dependency. A blocked item whose dependencies recovered still shows its block
until an explicit lifecycle action releases it. Each reason suggests one next
action; after that action, another hold may become visible. `next_in_line`
means the planner would admit it on the next pass; status separately reports
Aether disconnection, which stops dispatch.

`archon queue caps --budget-daily <usd>` and `--budget-total <usd>` raise
saved budgets until the global settings overlay is reset (0 removes the limit);
`--budgets off` stops enforcing every dollar budget until changed or reset,
including across daemon restarts, and
`--budgets on` enforces them again. Spend is recorded either way. Daily budgets
reset at local midnight. Capacity suggestions inspect running work, or raise
a limiting cap when a team can never fit. Disk reasons use the dispatcher's
current hold, without performing a disk check or garbage collection on reads.

Failed-stage chat outcomes show a short cause and
`archon queue show <id> --full`; full stage evidence and orchestrator summaries
are retained. On known
OSC-8 terminals (including Kitty, Ghostty, WezTerm, iTerm2, VS Code, Windows
Terminal and modern VTE), chat reports show an `open report` hyperlink. Its
target contains the full URL or encoded absolute file path. Pipes, unknown
or dumb terminals, and `NO_COLOR` use the full location as plain text;
`archon reports` and JSON retain the full location in all cases.

### Which commands start archond

A command that only reads never starts `archond` or Archon's `aetherd`. With
no daemon running it prints ``archond is not running (start it with
`archon daemon start`)`` and exits 1 (`unavailable` under `--json`). These
are `status`, `questions`, `log`, `cost`, `model-evidence`, `queue list`,
`queue show`, `queue wait`, `queue caps` without a change, `repo list`,
`initiatives` and `initiatives show`, `autonomy` and `settings` without a
change, `github-watcher` without a change, `orchestrator status` and `reports`.
`lessons`, `pipelines` and `doctor` read their files directly instead.

A command that changes something (`say`, `answer`, `queue add`, `cancel`,
`retry` and `steer`, `repo add`, `pause`, `settings --set` and `--reset`,
`lessons accept` and the other lesson changes, `reports reopen`,
`orchestrator restart`, …), the TUI, the line chat and `archon daemon start`
start archond when it is not running, and in dedicated mode Archon's `aetherd`
first. They say so on stderr, with the data directory and socket the new
archond owns. `archon mcp` starts archond for Aether's agents in the same way,
for a tool call that changes something; a read-only tool call never starts it.

Archon keeps its files in three places: the config directory, the data
directory and archond's socket. `ARCHON_CONFIG_DIR`, `ARCHON_DATA_DIR` and
`ARCHON_SOCKET` move them, and a private or test setup must set all three.
Where only some of them are set, a command could start an archond that
serves the default store under a private name, so nothing starts archond:
commands that would start it fail and say which variables are set, reads add
the same note, and `archon doctor` warns. `archon daemon run` (foreground or
`--detach`) still starts archond, as it is asked for directly, and prints the
same warning.

One archond owns a data directory. It holds a lock on `<data>/data.lock`,
which records its pid and socket, from before it opens the store until it
exits. A second archond started on the same data directory, under any
socket, exits with an error that names the first one's pid and socket.
`archon gc --offline`, and tools that open the store to write, hold that
lock shared: they are refused while archond runs, and archond does not
start while they hold it. `archon lessons`, which reads the store
directly while archond is not running, opens it read-only and takes no
lock.

### Pausing

`archon pause` holds work until `archon resume` with the same scope. What it
holds depends on the scope:

| Command | New work | Running stage agents |
| --- | --- | --- |
| `archon pause` | none starts | finish their stage |
| `archon pause --hard` | none starts | paused in Aether |
| `archon pause --repo R` | none starts in R | finish their stage |
| `archon pause --repo R --hard` | none starts in R | R's are paused in Aether |
| `archon pause --pipeline P` | none starts in P | P's are paused in Aether |
| `archon pause --item qi_…` | unchanged | that item's are paused in Aether |

A paused agent is held by Aether's subtree pause: the stage's lead and every
reviewer and worker under it, on any engine. Each finishes the turn it is in,
then waits with its conversation, worktree and task. `archon resume`
continues them where they were. The stage is not restarted and no agent is
replaced. `archon resume --repo R` and a plain `archon resume` also lift the
`--hard` part.

- An item pause needs an item that runs. One still queued, or blocked with
  no run, has no agents: pause its pipeline or repository instead. The pause
  ends with the item.
- A stage that starts while a pause covers it, such as review after
  implement, is paused within one sweep (seconds).
- An agent that several pauses cover is resumed once, when the last of them
  is lifted.
- A paused stage is not counted as stalled, and its 30-minute decision window
  after a text-only end waits; the window starts again in full when the pause
  is lifted. `resume_agent` is refused for it until then. While Aether holds
  a paused stage its timeout is moved, as for any held stage. The item's
  deadline keeps running, and so does the timeout of a lead that had already
  ended its turn.
- A lead that had already ended its turn has nothing running to pause.
  Status shows it as `not running (Aether refused the pause), wake held`:
  nothing wakes it until the pause is lifted, but helpers of its that still
  run are not paused.
- `--hard`, global or for a repository, is the operator's: it is set and
  lifted from the `archon` CLI on archond's host, or by the operator's own
  `/archon pause --hard` in chat and a repository's GitHub thread as
  [Operator authority](operator-authority.md) lists them. The orchestrator's
  `pause` and `resume` tools, the web app, a paired device of any role and an
  `archon` call made from an agent's shell are refused with `forbidden`, for
  the lift too, whether or not it says `hard`. The orchestrator may pause
  and resume a pipeline or an item.
- archond resumes a tree as a whole only when every agent in it that can
  still act is paused by archond. If someone resumed one of them alone
  meanwhile, archond resumes its own agents one by one, so a quota
  suspension of that agent is not lifted. A lead whose turn ended under the
  pause is kept paused by Aether for its next wake, and the resume lifts that
  too. It cannot while another agent of the tree is not paused or is paused
  by someone else: `archon resume` then says the lead's resume waits, status
  shows it as `being resumed`, and archond finishes once the tree's other
  agents have ended and no pause of someone else is left in it. Aether keeps
  a pause someone made of a whole tree on an agent that ended under it,
  until they resume that tree; a pause of one agent alone ends with the
  agent's turn and holds nothing up.
- An agent that someone else paused in Aether, for example with Aether's own
  CLI, is not archond's to resume. archond reads which agents of a tree are
  paused before it pauses the tree, beneath archived helpers too, and spares
  those: status adds `a pause in Aether that is not Archon's`, and on resume
  archond resumes the other agents one by one and leaves the spared ones
  paused for whoever paused them. While its own pause is in force archond asks again every minute, so
  it takes an agent once the other pause is gone. Two limits: an agent
  someone else pauses in the instant between that read and archond's pause
  counts as archond's, and so does one someone pauses together with the
  whole tree at the same lead, because Aether does not say who paused an
  agent. One paused later alone, or by a pause of a tree made above the
  lead, is left paused when archond resumes.
- A `--hard` pause set by an archond before 1.7.2 is taken over by the first
  sweep or the first pause or resume after the upgrade, whichever comes
  first, and status shows `the hard pause of an archond before 1.7.2`. That
  archond kept no list of what it paused. archond takes as its pause the
  agents held by a pause of the whole tree made at the stage's lead, which
  is how the old pause looks in Aether, and `archon resume` resumes them. An
  agent paused alone, or by a pause made above the lead, is left paused. A
  whole-tree pause someone else made at the same lead looks the same and is
  resumed with the rest.

`archon status` shows the pauses that hold agents (`agent pauses: …`) and one
`held in aether: …` line per agent with its stage, item, state and what holds
it. The orchestrator's `queue_status` and the chat header show the same.

archond records a pause before it asks Aether, and sends each pause and
resume under a key of its own. When Aether does not answer for an agent, the
command says which agents did not follow, status shows them as `being paused`
or `being resumed`, and archond asks again under the same key every sweep,
across a restart too, so nothing is paused or resumed twice. An agent whose
resume is still owed is shown as held by `a lifted pause (item …)`, beside
any pause put in force since; running `archon resume` for the same target
again, a pipeline removed since included, asks Aether again and reports the
agents that still did not follow. An agent is
resumed only if archond's own pause of it was acknowledged, and archond
reads the tree again before it resumes: it sends no resume when none of its
agents is paused any more. Aether's resume also lifts a provider's quota
suspension from an agent that is not paused, which archond must not do by
accident.

### A stage that ends in text

A stage agent should finish with Aether's `complete_task`. One that ends its
turn in plain text instead (Aether 1.5.4 marks the result
`ended_without_completion`) while its stage still owes a ship record, a review
record or a verdict is neither passed nor failed on that text. The stage stays
live and the orchestrator gets a `stage_ended_in_text` trigger with the item,
stage, run, agent, the agent's last message and what is owed. It then:

- resumes the agent with `resume_agent` (`archon resume-agent agt_… "Hand in
  the ship record for your commit."`): the agent continues the same stage
  attempt on a new Aether task, in its own worktree and conversation; or
- fails the stage with `fail_stage` (`archon fail-stage agt_… "why"`).

With no decision within 30 minutes, the stage fails with
`TEXT-ONLY END: … no resume or fail decision came within 30 minutes`; when
the owed record is a ship or review record, that refusal leads the error, so
the usual record repair still runs. The window does not run out while a
resume is being applied or a [pause](#pausing) holds the stage. A resume
Aether never answers is given up after 30 minutes and three tries, and one it
answers unreadably fails at once; the orchestrator is then asked to decide
again.

`resume_agent` wakes a held stage's agent, or messages a kept agent Aether
shows between turns (`ready` or `waiting`) on its own task, the task Aether
holds it on when its attempt recorded none. An agent still in its turn
(`running`), an agent state Archon does not know, a decision after the
30-minute window, and a second decision on a task an earlier one already
moved the stage from are refused, and nothing about its stage changes. While
a stage is held, or its resume is being applied, no late event of the old
task, deadline, stall or timeout settles it: only the decision does. archond stores
the resume before it asks Aether, under a key of its own, so one whose answer
was lost, or that a restart cut short, is asked again and applied once.
Within Aether's resume window (`[retention] resume_window_days`, 30 days by
default) the agent resumes in its own engine session. Past it, Aether starts a
new session from the agent's checkpoint, and the reply says `restarted from
its checkpoint`. An ended stage is not resumed: use `archon queue retry`.
An Aether older than 1.5.4 refuses with `resuming an agent needs Aether 1.5.4
or later`.

A reviewer that ends in text with its review record as its whole message (one
JSON object, fenced or not, labelled at most `Review result:` and followed at
most by a `VERDICT:` line) has that record read as its result. A structured
result always wins over the text, and a record quoted among prose is not read. A reviewer whose result holds no verdict record at all (under the role
strategy, no outcome) is asked once more, in its own conversation, for the
record in the exact shape (a role reviewer's names its role), and its lead
is told to wait for that answer; only if that answer is unreadable too is the
lead told to replace the reviewer.

### Steering an item

`archon queue steer <id> …` changes an item while it runs, and the
orchestrator does the same with `steer_item`. Nothing is cancelled and
queued again: the agents at work keep their context and their worktree.
Give at least one change; several in one command are applied together.

| Flag | What it does |
| --- | --- |
| `--note "…"` | Adds the text to the brief under a dated `## Amendment` heading and sends it to every agent working on the item now, helpers included. Later stages read it in the brief. |
| `--model <provider/model>`, `--effort <effort>` | Changes the model or effort of `--stage` (the running stage when omitted), within the model policy. A running agent ends its turn and goes on with its work on the new model; later attempts and retries use it too. |
| `--budget-usd <usd>` | Sets the item's budget. Running agents that carry their own cap get the difference, and the agents they delegated to are raised to it where theirs is lower. |
| `--extend <minutes>` | Gives the stage running now more time, up to 1440 minutes a steer, and the agents it delegated to the same deadline where theirs is earlier. |
| `--stage-timeout <stage>=<minutes>` | Sets the timeout of a stage that has not started yet, within `[limits] max_stage_timeout_minutes`; repeat for several. `queue add` and `queue retry` take it too. |
| `--abort` | Stops the agents of `--stage` now. The stage is then started again with a new agent, or passed over with `--then skip`, or the run continues at another stage with `--goto <stage>`. |
| `--remove <stage>` | Takes out a stage that has not started, for this run. |
| `--insert <stage> [--from <pipeline>] [--after <stage>]` | Adds a copy of a stage, from the item's own pipeline or another, among the stages that have not started. |
| `--switch <pipeline>` | Replaces the stages that have not started with what that pipeline runs after the stages both share. |

```console
$ archon queue steer 01k2 --note "Use the v2 client, not the legacy one."
Steered qi_01K2…: amended the brief.
$ archon queue steer 01k2 --stage implement --model claude-code/claude-opus-5-5 --effort high
$ archon queue steer 01k2 --abort --goto implement
$ archon queue steer 01k2 --insert verify --from refactor --after implement
```

A stage that already started keeps its shape: an insert lands after it, a
switch keeps it, and a stage that ran and is not running now cannot be
removed. To run such a stage again, abort the running one with `--goto`.
The model policy, the budgets and the review your autonomy settings require
hold for a steer as they do for an enqueue, and a refusal says which rule
it met. Steers survive a daemon restart: the run goes on with the stages
and decisions they left.

An item that is not running takes what it runs next: a note, a budget, a
stage's model (name the stage), and an insert or a switch. `--abort`,
`--extend` and `--remove` need a running item. A failed item given
`--insert` or `--switch` is queued again on the same branch and worktree,
with what its failed run committed; this is how an item whose stage gave
up with `ESCALATE:` continues on a stronger pipeline instead of starting
over. A cancelled item takes no stage change and a succeeded one no steer
at all until it is retried. `archon queue retry` queues a succeeded item
again on its branch, delivering into the pull request it has; an item
waiting on it waits for it to succeed again, and the retry counts against
the run that passed.

`archon model-evidence` counts a routing miss when `--switch` revives an
escalated run on a different pipeline. Each miss belongs to the pipeline the
failed run was using and the local day it finished. A count covers the
recorded routing decisions in that repository and pipeline. The report
shows `misses=unknown` when it has no classified decisions and lists failed
runs with missing evidence as `unclassified`.

Every steer is recorded with who made it (`operator` or `orchestrator`) and
what it changed. `archon queue show <id>` lists them, and the feed has a
`Steered …` entry for each. An item switched to another pipeline keeps the
name it was queued with, and `queue show`, `queue list` and `status` print
both, as in `direct → adaptive`.

### Stacked changes

An item that `depends_on` an unmerged item of its own repository stacks on it:
its branch forks from the first unmerged parent's, and `archond` opens its
pull request against that branch. One stacked on a passed `review` item
starts from the head it passed instead (see
[Reviewing a contributor's pull request](#reviewing-a-contributors-pull-request)).
Other parents are merged in. A parent's merge retargets the child PR; later parent commits are merged
forward. Conflicts create a fix item on the child branch, visible in the queue.

A parent merged on GitHub as a squash or a rebase leaves the base holding its
content under commits of its own, which a plain merge into the child would
conflict with. Once the child's last parent settles, `archond` checks that a
commit of the base has the parent head's very tree, or carries patches of the
same patch ids as the parent's own commits, and then merges the base into the
child as if it forked at the parent's head: a content-neutral `merge -s ours`
when the tree is the parent's. The child's pull request gets it as a
fast-forward, never a rebase or force-push, once per merged parent; a child
still running then is restacked once it is delivered, not while agents work
in it. A base that holds more than the parent is merged as git would; when
that conflicts, nothing is written and the operator is told to run `archon
queue refresh` on the child, which merges the base with an agent resolving
it.

### Work onto an existing pull request

`onto` names an open pull request an item's change is for, instead of a new
one: `{item: "qi_…"}` (the pull request that item delivered to), `{pr: 100}`
or `{branch: "feat/x"}` (the one open pull request of that head branch); the
CLI takes `queue add --onto <item|number|branch>`, and initiative members
take it too. `archond` resolves it at enqueue and freezes the pull request's
identity, head repository, head and base branches and head commit, which
`get_item`, `queue show` and the orchestrator's briefing show. A closed or
merged pull request, or one whose head is in a fork or in a repository your
`gh` cannot push to, is refused then with the reason (unless the item's
pipeline pushes nothing, as [`review`](#reviewing-a-contributors-pull-request)
does), as is `onto` together with `depends_on` or with a pipeline that does
not work in a worktree. The item's branch starts from the frozen head commit,
and the agents of an item that delivers into it are told to review their change
against it. Each start also fetches the pull request's base branch from
`origin`, so the pull request's own diff is measured from where its head left
that base as it is now, however far behind your checkout is; only
`origin/<base>` moves. A base that cannot be fetched fails the item with the
reason. A replay with the same
idempotency key returns the item as first frozen, without asking GitHub again.

At ship, `archond` pushes the reviewed commit onto the pull request's head
branch by fast-forward only, one item per pull request at a time, and the
item succeeds once GitHub shows that commit as the head: its summary ends
`SHIPPED: updated #100 to <sha> (<url>)`. The pull request's title, base and
the owner's text in its body stay as its owner left them, apart from its
[risk label](#risk-labels) and Archon's own sections (the summary and evidence at the top, the Risk section at the foot), and nothing is merged: `archon merge`, `/merge`,
`request_merge` and `merge=auto` all refuse such an item and name the pull request to
merge by hand, or a `review` item to queue onto it. When the head moved
since enqueue (someone else pushed), delivery fails naming both commits
instead of force-pushing; queue the work again `onto` it to start from the
new head. A reviewed commit that already holds the new head, as when that
head was merged into the item's branch, is pushed as a fast-forward from it,
and `archon queue refresh` on such an item freezes the new head in place,
queueing nothing. The push goes only to the repository holding that head: an
`origin` naming another one, after your `insteadOf` rewrites, is refused,
and `pushInsteadOf` does not apply to it. A delivered `onto` item has no
branch of its own on `origin`, so it is not refreshed and an item depending
on it in the same repository does not start: queue that work `onto` the
item instead.

### Reviewing a contributor's pull request

Someone else's pull request, a fork's included, gets the `review` pipeline:
`archon queue add --pipeline review --onto 123 "Review #123"`, or `onto:
{pr: 123}` from the orchestrator. Because that pipeline pushes nothing, its
item may name a fork or a repository your `gh` cannot push to. It starts
from the frozen head (a fork's is fetched from `refs/pull/123/head`), and its
lead has the whole pull request, from its merge base with the base branch,
reviewed at the item's `review` level (`standard`, one reviewer, by
default) while it runs the checks. It commits nothing; a review whose
branch moved off the frozen head is refused. A pass records the exact head
its reviewers passed, which `queue show` and `get_item` show. A fail is a
recorded verdict too: the lead completes with `VERDICT: FAIL` and its
findings, the item fails with them, and `archon model-evidence --pipeline
review` counts it in the lead's pass share.

`archon merge`, `/merge` and `request_merge` of that item then merge the
pull request, under the usual confirmation or `grant_merge`, only:

- at the head the review passed: a head that moved since (the contributor
  pushed again) is refused with both commits; queue a new `review` item;
- with every check green, read again just before the merge:
  `--ignore-checks`, a confirmation's `yes ignore-checks` and
  `merge_waive_checks` do not apply to it. A check that fails in the
  moment after that read is not seen: required checks in branch
  protection or a ruleset close that gap;
- by the first method the repository allows, pinned to that head, so GitHub
  credits the contributor as the author; `merge = auto` never applies.

The review covers the pull request from where it forked off its base at
review time. A base branch force-pushed back past some of its commits
afterwards brings those commits into the merge unread; branch protection
that forbids force-pushes to the base prevents it.

An item with review level `none`, or whose reviewers did not pass, has no
review on record and merges nothing. A `review` item is never refreshed:
`archon queue refresh` refuses it, so its frozen head never moves under its
review; queue a new one to review a moved head. Nor is one that another
item depends on retried: that item ships on the strength of its pass.

**Building on it.** An item that `depends_on` a succeeded `review` item (no
`onto`) starts from the head that review passed and opens its own pull
request into the reviewed pull request's base branch. Archon pushes nothing
to the contributor's branch. At ship it checks that the reviewed pull
request is still open, or merged, at that head and that those commits sit
unchanged beneath the item's own. Only commits after that head need the
repository's git identity, unless the base branch on GitHub already holds
them. A rebased, amended or squashed contributor commit, or any other
foreign commit, is refused as before, and so in an item queued on top of
it, at any depth. Archon never restacks such an item in place when a
parent moves or merges; it leaves the branch as delivered and tells you.
Once none of its parents is open, `archon queue refresh` restacks it
through a refresh item that makes the same checks. If the contributor's pull request is
later squash-merged at that head, the stacked pull request still carries
the original commits; `archon queue refresh` merges the new base into it
and keeps the same checks. One merged at a different head is refused.

In a `ship = local` repository there is no pull request: `onto` names a
finished item (`{item: "qi_…"}`) or the branch its last run left
(`{branch: "…"}`), and the new item, with its own pipeline, title and brief,
works on that branch in that item's worktree, like a refresh: it waits while
the item runs, its agents are told, its review reads the whole branch, and it
ships as a local commit on top. Refused with the reason: `{pr: …}`, an item of
another repository, one still running or without a branch, a refresh or
earlier `onto` item itself (name its owner), one stacked on an unmerged
parent, a team run, one with a fix, refresh or `onto` item still to finish,
and a team pipeline; initiative members cannot take it there.

### Risk labels

Every pull request Archon opens or updates carries exactly one label,
`risk: low`, `risk: medium` or `risk: high`, and a section at the top of
its body headed `Risk: <level>`. That covers new pull requests, deliveries
`onto` an existing one, a run's last fix after a fix loop, refreshes,
team pipelines and integration-branch promotions. `archond` creates the
three labels in the repository when it lacks them: green, yellow and red,
each with a one-line description of what it means for merging.

| Level | What it means |
| --- | --- |
| `low` | May be merged automatically, with no human review. |
| `medium` | Needs at least one human reviewer; agents must not merge it. |
| `high` | Needs at least two human reviewers who read the functional code changes. |

Agents pick the level by one rubric, and pick the higher level when in doubt:

- `low`: docs, comments, tests only, typo or formatting, and small isolated
  changes with no behaviour change, or a trivial one fully covered by tests.
- `medium`: contained behaviour changes and new features behind existing
  interfaces, plus minor dependency bumps.
- `high`: security, auth, permissions, or anything touching secrets;
  persistence formats and migrations, data deletion, concurrency or locking;
  protocol, API or CLI changes that break callers; merge, push, ship,
  release or deploy machinery; and large cross-cutting refactors.

The stage that writes the ship record proposes the level with its evidence
in a `risk` key of its result; a reviewer it delegated, or a later review
stage that passes, confirms it or changes it with a reason, and the
reviewer's call stands. With no valid proposal the level is `high`, whatever
a reviewer calls it. Archon applies the result at delivery and judges it
again whenever new commits land: a refresh or a fix replaces the label,
while commits delivered `onto` someone else's pull request never lower the
label it already has. A pipeline that ends in a ship agent has Archon label
the pull request that agent opened by the agent's own `risk` call. An
integration-branch promotion is always `high`, and `archon promote` says
how labelling it went.

Every delivered pull request reads top to bottom:

1. `Risk level: <level>` and "What changed": the stage's terse
   before-and-now summary (`pr.summary`).
2. Evidence: the outcome, before and after where possible. Screenshots sit
   side by side for a visible change, a table holds numbers (timings, sizes,
   counts), and output blocks show behaviour. A change with nothing to show,
   such as docs or a pure refactor, says "No before/after evidence:" and
   why.
3. Technical detail: the stage's `pr.body`, the approach, files and checks.
4. The Risk section: what the level means, then, folded, who chose it and
   why, the diff's size against its base, the areas and files it touches
   and whether they are only tests and docs, the checks the agent ran, the
   review on record and the label.

Archon rewrites only its own sections, in place, on every refresh, retry or
`onto` delivery; text you add between them stays. Agents save screenshots
under `.archon/evidence/` in their worktree, never committed. Archon uploads
them to `refs/archon/evidence/<item>/<commit>` in the same repository, never
to the pull request's branch, so they work for a private repository with no
new credential. A screenshot that cannot be uploaded is said in the section
and the summary, and the delivery still succeeds. Evidence refs are kept;
delete one with `git push origin :refs/archon/evidence/<item>/<commit>`.
A missing summary or evidence is said too, never silently left out.

The level is kept on the item: `get_item`, `list_queue`, `queue list` and
`queue show` show it, and the run's summary has a `RISK:` line before
`SHIPPED:`.

The label is strictly advisory. Archon changes no merge, auto-merge, gate,
review count or approval by it, and no agent merges a pull request because
of it. When GitHub refuses a step (no permission to create labels, say),
the delivery still succeeds, and the summary and the section say what to
set by hand.

### Coordinated changes across repositories

Ask for one initiative when a request spans repositories. Its shared contract
states the API names, formats and rollout rules each member must follow.
`enqueue_initiative` accepts a title, contract (up to 2 KiB), and 1 to 16 members with
`repo`, `brief`, optional `title`, `pipeline`, `model_plan` and `autonomy` (as
in an enqueue), and `after: [0, ...]` indices of earlier members. Supply an
`idempotency_key` when retrying a request. Set `atomic: true` to keep all PRs
draft until every member passes; they are then readied together and you merge
them, so an atomic member asking for `merge: auto` is refused. The daemon
adds a “Part of …” section with sibling PR links and reports one group outcome.

`archon initiatives` lists groups; `archon initiatives show ini_…` shows the
shared contract and members. `archon queue show qi_…` names its initiative.
`update_initiative` appends to the shared contract or replaces it when what was
agreed changes, and tells live member leads the whole new contract.
From the CLI, `archon initiatives create request.json` sends the same request
from a JSON or TOML file, `archon initiatives update ini_… --append-file
more.md` appends, and `--contract-file revised.md` replaces (`-` reads stdin
for either). Like an item, an initiative can be named by the start of its id:
`archon initiatives show 01k2`. `[limits] initiative_members` and
`initiative_contract_bytes` raise the 16 members and 2 KiB
([configuration](configuration.md#structural-limits)).

`archon initiatives cancel ini_…` stops unfinished members and leaves successful
branches and PRs in place. `archon initiatives retry ini_…` resumes failed,
cancelled and blocked members on their existing branches once no member is
active. Successful members are preserved. A member failure holds queued siblings;
retry the initiative to resume them. Retrying an individual member of a `done` or
`failed` initiative reopens the initiative (as `open`, announced again when it
finishes), so its state always follows its members and its pull requests go back to
draft until every member has succeeded. A member of a `cancelled` initiative is not
retried alone: `archon initiatives retry ini_…` retries the group.

## Using Archon from Aether's remote app

This depends on an Aether build that has the remote app (a web app
`aetherd` serves to a paired phone or browser). It has not been tested
against one: what follows is what Archon's side provides.

The remote app shows an Aether instance's agents and their chats. Archon's
orchestrator is an agent of **Archon's own** Aether instance, so the app has
to be served by that instance, not by your everyday Aether:

- Enable and pair the remote listener on Archon's instance, with
  `archon aether remote …` in place of `aether remote …`.
- Give that instance its own `[remote] address` in
  `~/.config/archon/aether/config.toml`. The default, `127.0.0.1:8377`, is
  the one your own Aether uses, and two daemons cannot bind it. Restart
  Archon's aetherd afterwards (`archon daemon stop`, then `archon`).
  `archon setup --resync` rebuilds that file from your own Aether config, so
  set the address again after a resync.

What works from the app, because it is all text in the orchestrator's chat:

- Talking to the orchestrator, and reading its replies, item outcomes and
  the stage messages it echoes.
- Seeing a gate: when a proposal or report gate opens, the orchestrator
  restates it with its number and a summary.
- Answering a gate or question: send `/answer <n> approve`,
  `/answer <n> reject` or `/answer <n> <feedback>` as the whole message.

What does not: the Lavish page of a gate is a link to `127.0.0.1` on
Archon's machine and does not open on a phone; the `archon` CLI, its line
chat and `archon questions` are not in the app; there are no Archon views.
For a push to the phone when a gate opens, set `[notify]`
([push notifications](configuration.md#push-notifications)). An aetherd with a
notification center also lists open questions and outcomes there
([Aether's notification center](#aethers-notification-center)). Chat answers need the default
dedicated mode (see
[Answering in the orchestrator's chat](#answering-in-the-orchestrators-chat)).
A device paired as an observer cannot answer: Aether does not treat it as
you.

## Autonomy levels

Each item carries five knobs. The orchestrator sets them from the change's
risk and from what you told it, within a ceiling that only you can raise.

| Knob | Values (default first) | What it changes |
| --- | --- | --- |
| `review` | `standard`, `strict`, `none` | how much independent checking the change gets. With no pipeline named, `standard` or `strict` runs `adaptive`, `none` runs `direct`, and no level runs the repository's or configured default pipeline, else `direct`. Adaptive uses at least one verification role for standard and at least two for strict. Its legacy strategy and swarm use one reviewer for standard and three for strict. None skips review. `direct`, the quick build, takes no review: it always runs at `none`, a repository or global default never applies to it, and `standard` or `strict` on it is refused. Any other pipeline has the level its gated stages give it, whatever its reviewer count: a gated review or test stage makes it `standard` and both make it `strict`, so `refactor` is `strict` with one reviewer |
| `proposal` | `off`, `lavish` | `lavish`: a proposal page first, and nothing is built until you approve it |
| `report` | `off`, `with-pr`, `before-pr` | a change report in the PR; `before-pr` waits for your approval before the PR |
| `merge` | `manual`, `auto` | `auto`: Archon asks GitHub to merge the PR once its checks allow |
| `tools` | `guarded`, `yolo` | `guarded`: a stage agent delegates only when its stage sets `allow_delegation`. `yolo`: every stage agent may delegate, and nothing waits for approval |

Answer a waiting proposal or report in chat with `/answer <n> yes`,
`/answer <n> <feedback>` or `/answer <n> reject`, with `archon answer <n> …`, on
its Lavish page, or with `/answer <n> …` in the terminal UI (see
[Answering in the orchestrator's chat](#answering-in-the-orchestrators-chat)).
A question keeps its number for good: if it was answered
elsewhere in the meantime, the answer is refused instead of reaching another
question.

A direct item also has `escalate` (`on` by default). Only you can turn it
`off`, to accept the risk of a risky change instead of having it escalate
([the `direct` pipeline](PIPELINES.md#direct)). It is not part of the ceiling.

The built-in ceiling allows everything except `merge = auto`. You set the
defaults and the ceiling in `[autonomy]` in the config, or per repository
with `archon repo set <repo> --autonomy-max review=none,merge=auto`. A
repository's own `.archon/config.toml` can only lower them.
`archon autonomy direct "…"` records a standing instruction, such as
"auto-merge docs-only changes today". To authorize proceeding with recorded
deviations and assumptions without waiting, an operator records a directive
with `archon autonomy direct --clarifications proceed --hours 12 "Going to sleep"`.
The authorization expires or is revoked with that directive; agent-created
directives cannot grant it. Decisions remain visible in the end-of-run review.
`archon autonomy` shows the defaults,
the ceiling and the directives. See
[`docs/ARCHITECTURE.md` §18](ARCHITECTURE.md#18-autonomy).

### Merging on request

`merge = manual` leaves a pull request for you to merge, but you can have
Archon merge one without raising the ceiling:

```sh
archon merge <item>                  # also /merge <item> in archon chat
archon merge <item> --ignore-checks  # merge although checks are red or pending
```

Archon merges only an item that succeeded and whose pull request is open,
not a draft, mergeable, on the right base, with no unmerged stack parent,
and still at the commit its review passed. It merges by the first method the
repository allows, pinned to that commit, never with `--admin`. A head
that moved since keeps the review only when every commit after it is a
merge of a commit the pull request's base holds, made as `archond` makes
them when a parent landed as a squash or a refresh merged the base in
place: git's own merge with no conflict, or one that keeps the branch's
tree over a landing whose exact content is in recorded stack ancestry outside
the base, or in an ancestor merged earlier in the checked chain. The merge then
goes ahead at the new head and its record says the review carried over and
why; a resolved conflict, an added change or any other commit is refused
as before, and needs a retry. Checks
must be green unless you acknowledge them. A refusal says why, is recorded,
and merges nothing. `archon queue show <item>` prints a `merge:` line. A
pull request Archon did not open merges only through a `review` item queued
onto it; see [Reviewing a contributor's pull request](#reviewing-a-contributors-pull-request).

You can also just tell the orchestrator "merge it", in chat or in a GitHub
request with operator standing. It cannot merge by itself: it calls
`request_merge`, and Archon asks you `Merge …?` as a numbered question.
Answer `/answer <n> yes`, `/answer <n> yes ignore-checks` or `/answer <n> no`. The
orchestrator cannot answer it for you. A whole-message `/merge <item>` in
the orchestrator's Aether chat merges at once, in dedicated mode only.

To skip that question for a repository, grant it:

```sh
archon repo set <repo> --grant-merge true   # false withdraws it
```

The grant has no expiry and is independent of `merge = auto`. Under it, a
request for a reviewed item whose checks are all green merges without a
question. Red checks, or an item with `review = none`, are still asked.
`archon autonomy` and `archon status` show the grant, and `archon status`
any merge waiting for you. See
[`docs/ARCHITECTURE.md` §18.6](ARCHITECTURE.md#186-merges-the-operator-asks-for).

### Who speaks as you

The orchestrator takes instructions from you in the terminal UI,
`archon chat` or `archon say`, and from a
relay Archon authenticated as yours. A request from GitHub is an external
request: the orchestrator answers, researches and queues work within what
you already allowed, and will not record directives, register repositories,
pause globally, or choose `merge: auto` or `tools: yolo` for it, whoever
wrote it.

`archon github-watcher operators <LOGIN>...` changes that for the GitHub
accounts you list, and only for them: their own requests then carry your
authority, up to the ceiling. It is off until you set it, and
`archon github-watcher operators --clear` turns it off again. A listed
account is as powerful as you are at your terminal, and losing it means
losing that authority, so list only accounts you would hand your terminal
to. Aether decides whether a request qualifies (the login, its right to
dispatch on that repository, and that it alone wrote the text); Archon only
passes that decision on. Only you, at your terminal, can set the list: no
GitHub request, agent or MCP tool can. After an upgrade, run
`archon orchestrator restart` before you set it: archond refuses a list
while the orchestrator that takes GitHub requests runs older instructions,
which do not know operator standing. See
[Operator logins](github-watcher.md#operator-logins).

Authority is checked by archond, not by the model. Whole-message commands,
which you send in chat and not in a shell, so `archon --help` does not list them
(`/answer`, `/approve`, `/reject`, `/merge`, `/archon set --repo …`,
`/archon pause --hard`, `/archon repo remove`, `/archon undo N`) work from
your chat and from a listed GitHub operator. In prose, the orchestrator
cites your message with `request_authority`; a change that loosens a limit
comes back as a question only you can answer, and applies only if nothing
changed meanwhile. Every use is in the feed as an Authority entry, and
repository and caps changes can be undone. See
[Operator authority](operator-authority.md).


## Schedules

You can ask the orchestrator for recurring work in chat, for example "every
weekday at 9, list the items that failed overnight". It creates an Aether
schedule that delivers the request to its own inbox (`create_schedule`), and
shows or changes its schedules when you ask (`list_schedules`,
`update_schedule`). Each delivery reaches it as a message to act on; work it
enqueues goes through the queue like any other item.

Scheduling itself belongs to Aether. Archon has no separate schedule command.
Use `archon aether schedule --help` for the scheduling interface of the
installed Aether version. It supports recurring inbox delivery and fresh-run
schedules. Target Archon's orchestrator for recurring requests that should
enter its queue; a fresh Aether run does not itself become an Archon item.
See [Aether's documentation](https://github.com/mengsig/aether).

For benchmark results and the crate layout, see [development and benchmarks](development.md).

## Lean host context

To reduce the host tools loaded into newly created Claude Code sessions, set
`host_context = "lean"` under `[aether]` in `config.toml`. Full context remains
the default pending quality benchmarks. Lean removes skills and non-Aether
host MCP servers while keeping Aether's MCP (including Archon's tools),
built-in tools, CLAUDE.md, hooks and settings. Codex ignores the setting.

Restart `archond` to reload the config, then use `archon orchestrator restart`
for a new orchestrator; already created agents and resumed fix attempts keep
their original context. Run `archon doctor` to see the requested and effective
policy. If Aether does not advertise support, Archon creates agents with full
context and logs a warning. Pending lean requests also fall back to full
if support disappears, with one warning per changed stage or node. Stage
records and `archon model-evidence` retain the effective policy for comparing
cost and outcomes; Codex stages always record full. See the
[configuration reference](configuration.md) for the full contract.

### Approved intent and acceptance

Approved intent applies only to a ledger or design the operator approved. A plain
brief creates no ledger and needs no `requirement_results`. `approve_intent` files
an immutable requirement ledger against an authenticated operator inbox message.
`operator_words` must be that message verbatim, and each reference image must be
one the operator attached to it, which archond checks against the image digests
Aether recorded for that message. The ledger must list every image attached to
the message, once each. An inbox approval accepts nothing else: a requirement
list, a file path, an artifact written in the message, or a viewport, theme or
state set on an image is refused, so a written ledger or such image context
becomes approved intent only through a gate. A new Lavish
proposal displays its ledger alongside the reference
images and freezes it when approved. Enqueue and initiative members bind `{id,
version, requirements}`. An empty requirement list selects the whole ledger, and
archond stores the binding with every selected id spelled out. Work onto an item's
PR inherits its binding, as do retries and refreshes.

Every stage receives the words, selected requirements and preserved references.
Aether daemons advertising `references` receive image attachments; older daemons
receive explicit paths and instructions to pass them to children. HTML approvals
preserve embedded and local raster image references. Remote image URLs and
unsupported image types fail explicitly; supply local PNG, JPEG, GIF or WebP
references. Artifacts are hash checked again when consumed.

The stage that finishes the build submits `requirement_results` for every selected
requirement, with evidence and reference/built pairs for visual requirements. Its
contract shows the exact shape, one entry per id. `status` is `implemented`,
`deviation` or `blocked`; `pass`, `done` and `met` count as `implemented`. A missing
or malformed result, empty evidence or a bad visual pair gets the one automatic
repair (`[review] auto_repair`), whose note quotes the allowed values; a blocked
requirement fails. With no build evidence on record, as in a validation-only
pipeline, the `intent-acceptance` stage reports the results itself under the same
contract and repair. Archon prefers a judge apart from every builder and a
different vendor. Approved reference images require a vision model. If no
independent model is available, the strongest permitted model judges and the
outcome records `acceptance: not independent`. Enabling
`[review] independent_acceptance` refuses that fallback.

For a live design item, a permitted, capable judge pinned to
`intent-acceptance` takes precedence. A judge that shares a builder’s model
or vendor counts as dependent, including a pinned judge. Archon skips spent
providers and tries another eligible judge after a quota failure. When all
eligible providers are spent, the first attempt fails and a retry waits for
available quota.

Missing or blocked
requirements, changed images, unexplained gaps and unapproved deviations cannot
pass.

Deviations show a comparison page and wait for approval by default. An active
operator `--clarifications proceed` directive permits recorded deviations without
waiting. The run publishes one final “Deviations to review” page, including
clarification fallback assumptions. Clearing or expiring the directive restores
the default for future decisions.

`get_item`, item completion news and PR bodies expose acceptance separately from
code review and CI, pinned to the commit, tree and intent version. A new commit
invalidates acceptance even if the tree is identical. Once a worktree is removed,
Archon checks the retained branch; a missing branch cannot establish readiness.
Existing items created without an intent or proposal ledger retain their original
pipeline behavior.
