# Writing Archon pipelines

A **pipeline** is a directory: one `pipeline.toml` plus one Markdown prompt
per stage. To add a pipeline, you drop a directory in place. You do not
change any code, rebuild anything, or restart the daemon. Archon reads the
catalog again at every enqueue and again when an item dispatches, so a new or
edited pipeline is live for the next item. Editing or deleting a pipeline while
an item waiting on it is queued fails that item with "pipeline not found".

This guide covers where pipelines live, the file format, how a run moves
through stages, the template variables, and a complete worked example. The
contract behind it is [ARCHITECTURE.md §8](ARCHITECTURE.md#8-pipelines).

## Where pipelines live

Archon looks in three places. A later source replaces an earlier one **by
name, as a whole directory**:

| Precedence | Location | Visible to |
| --- | --- | --- |
| 1 (lowest) | Built-in: `pipelines/<name>/` in the Archon repository, compiled into the binary | everything |
| 2 | User: `$ARCHON_CONFIG_DIR/pipelines/<name>/` (default `~/.config/archon/pipelines/<name>/`) | everything |
| 3 (highest) | Repository: `<repo>/.archon/pipelines/<name>/` | items in that repository only |

- A directory counts as a pipeline only if it contains `pipeline.toml`. Other
  directories, loose files and hidden entries (`.name`) are ignored. A
  `pipeline.toml` that exists but cannot be read (a dangling symlink, a
  directory, missing permissions) still counts, and is reported as broken.
- An override replaces the **whole** pipeline. It inherits no stages or
  prompts from the pipeline it shadows. To tweak a built-in, copy its
  directory from `pipelines/` and edit the copy.
- A pipeline that fails to parse or validate is left out of the catalog and
  reported with its path and the reason. It **never falls back** to a
  lower-precedence pipeline of the same name: the name stays unavailable
  until you fix the file, so a typo cannot silently run different stages.
  `archon pipelines check` and the orchestrator's `list_pipelines` both show
  these problems.
- A repository can hide pipelines from its items with
  `<repo>/.archon/config.toml`:

  ```toml
  [pipelines]
  disabled = ["performance"]
  ```
- A pipeline that learning proposes is written to the user directory as
  `<name>.proposed/`, which the catalog ignores. It was checked like any
  pipeline of yours; read it, then `archon pipelines accept <name>` renames
  it to `<name>/`, after checking it again. A pipeline of that name already
  there is never replaced.

## Quick start: add a pipeline

The repository ships a complete example,
[`docs/examples/pipelines/bugfix-tdd/`](examples/pipelines/bugfix-tdd/). It
reproduces a bug with a failing test, fixes it, gets two independent reviews
with a fix loop, and ships. To install it for every repository:

```sh
mkdir -p ~/.config/archon/pipelines
cp -r docs/examples/pipelines/bugfix-tdd ~/.config/archon/pipelines/
archon pipelines check        # lists it, or explains what is wrong
```

To make it available to a single repository only, copy it to
`<repo>/.archon/pipelines/bugfix-tdd/` instead. That copy wins over a user
pipeline of the same name.

The orchestrator now sees `bugfix-tdd` in `list_pipelines`, and its stages,
gates and nudges when it names it there, and can enqueue items with it. A test in
`crates/archon-pipeline/tests/catalog.rs` copies this exact directory into a
temporary user directory and runs it through the engine, so the example
cannot rot.

The orchestrator may also write a pipeline itself when you keep asking for
the same shape of work. It saves one to the user pipelines directory only
after `archon pipelines check` passes, tells you its name, and never
overwrites a pipeline it did not write. A repository pipeline
(`<repo>/.archon/pipelines/`) it only proposes, and adds as an item once
you agree.

## `pipeline.toml`

```toml
[pipeline]
name = "bugfix-tdd"          # required; must equal the directory name; [a-z0-9-]+
description = "Reproduce, fix, review twice, ship"   # required; shown to the orchestrator
version = 1                  # required; the schema version, only 1 exists
workspace = "worktree"       # worktree (default) | repo-readonly | scratch
requires_repo = true         # default true; false lets items run without a repository
alone = false                # default false; true: a delegating lead starts no worker, only its reviewers

[pipeline.review]            # optional; see "A declared review"
level = "standard"           # none | standard | strict: the level an item gets unless it asks
stage = "build"              # the work stage that holds the review

[pipeline.ship]              # optional; see "Shipping": archond ships, no agent does
stage = "build"              # the stage whose result names the commits to ship

[nudges]                     # optional advice to the orchestrator; never enforced
tier = "balanced"            # fast | balanced | strong | frontier (strongest = strong)
independent_reviewers = true # reviewers discover independently (another provider counts)
notes = "When to use this pipeline."

[[stage]]                    # one or more, run in order
id = "review"                # required; [a-z0-9-]+, unique
kind = "review"              # required; propose | work | team | review | test | ship | report
prompt = "review.md"         # required; a file directly in this directory
fan_out = 2                  # default 1; parallel agents, 1..=16 (a team's is its roles)
gate = "all_pass"            # default none; none | all_pass | majority | any
timeout_minutes = 60         # deprecated, stops nothing: default 120, 1..=43200 (30 days); the hang guard stops a stage
effort = "medium"            # default medium; what a model_plan gets without an effort, above it needs a model_reasons entry
min_effort = "medium"        # optional minimum effort for learned routing
min_tier = "strong"          # default: the tier asked for; the lowest tier a weighted provider may offer here
tier = "strong"              # default: the pipeline's default choice; this stage's tier when the plan names no model
allow_delegation = false     # true lets the stage agent delegate, whatever the item's tools
nudge = "Advice for this stage's model choice."
on_fail = { goto = "fix", max_loops = 2 }   # optional fix loop; `when = "environment_finding"` loops only for a `fail` naming an environment fault
scenarios = "lenient"        # default lenient; strict lets archond fail a test stage on its scenario list (see "Strict scenarios")

[[stage]]                    # a team stage (see "Team stages")
id = "build"
kind = "team"
prompt = "build.md"
roles = ["api", "ui"]        # required on team stages; 2 to 8, [a-z0-9-]
role_prompts = { ui = "Own the CSS; never touch src/api/." }   # optional, per role

[[stage]]                    # a team whose roles a plan gives it (see "Team stages and swarm plans")
id = "workers"
kind = "team"
prompt = "workers.md"
roles_from = "plan"          # an earlier one-agent work stage that commits a swarm plan
```

Unknown keys are errors, so a misspelt field cannot be silently ignored.

### Workspace modes

| Mode | The stages work in | Use it for |
| --- | --- | --- |
| `worktree` | A fresh git worktree and branch per run, forked from the repository's base branch. All stages of the run share it, and a fix loop reuses it. A team stage's roles each get a worktree of their own beside it (see "Team stages"). | Anything that changes code. Requires `requires_repo = true`. |
| `repo-readonly` | A snapshot: a detached worktree of the repository's current `HEAD` commit, made for the run and removed with `--force` when it ends, however it ends (`archon gc` collects one left behind). Uncommitted changes in the operator's checkout are not in it, and nothing written there reaches that checkout. It is read-only by instruction only; nothing enforces it. Without a repository, a scratch directory. | Questions and analysis (`ask`). No `propose`, `report` or `ship` stages, because they write into the workspace and nothing in it is kept. |
| `scratch` | An empty per-item directory, kept after a non-shipping success until `worktrees.gc_after` (or an explicit gc cutoff). Published HTML and relative assets normally have durable copies under `<data>/reports/<report-id>/`, independent of workspace retention; if copying fails, the original page is published with a warning and shares workspace retention. | Work that needs no repository. |

### Validation rules

Archon checks these when it loads a pipeline. Each error names the stage and
the field:

- `name` equals the directory name and matches `[a-z0-9-]+`. `version` is 1.
- There are 1 to 32 stages. Stage ids are unique and match `[a-z0-9-]+`.
- No stage takes a reserved id: `budget`, `ship` or `recovery`. Archon fails
  a run under these ids for its own stops (the item's dollar budget, the
  delivery of a `[pipeline.ship]` record, and a run it could not resume), so a
  stage of the same id would blur its own failure with that stop. The one
  exception is a `ship` stage of kind `ship`, the pipeline's own ship agent.
  Rename any other stage, for example `budget` to `budget-stage`. `archon doctor` lists a user pipeline
  that breaks this rule, and its name stays unavailable until it is renamed.
- Each `prompt` is a plain file name (no `/`, no leading `.`) that exists in
  the directory. Symlinks are followed only while they stay inside the
  pipeline directory. Files are limited to 256 KiB.
- `fan_out` is between 1 and 16. A value above 1 is refused for `work` and
  `ship` stages, because parallel agents would write to one worktree.
- A `team` stage lists 2 to 8 `roles`. Each is unique across the pipeline,
  1 to 32 characters of `[a-z0-9-]`, starts and ends with a letter or digit
  and has no `--`. Leave `fan_out` out, or set it to the number of roles.
  `role_prompts` may only name listed roles. A team stage has no `gate`,
  and it needs `workspace = "worktree"`. `roles` and `role_prompts` are
  refused on other kinds.
- A team stage with `roles_from` lists no `roles`, `role_prompts` or
  `fan_out`: the swarm plan of the stage it names gives them at run time.
  That stage is an earlier `work` stage with one agent, and no other team
  stage takes its roles from it. `roles_from` is refused on other kinds.
- A stage's `tier` is no lower than its `min_tier`.
- A `gate` other than `none` is only allowed on `review`, `test` and `report`
  stages. `review` and `test` stages must have one (`all_pass`, `majority`
  or `any`): their agents return a verdict, and `gate = "none"` would ignore
  it.
- `on_fail.goto` names an **earlier** stage, and `max_loops` is at most 10.
- `on_fail.when`, when set, is `"environment_finding"`, on a gated stage that
  is not a team: it reads the findings of a verdict that reads as `fail`.
- `scenarios = "strict"` is only allowed on a `test` stage with one agent.

These bounds (32 stages, `fan_out` 16, `max_loops` 10) belong to the file
format and are the same on every installation, unlike `[limits]`: a
pipeline that loads on one machine loads on every other, and a run's frozen
copy loads again after any configuration change. How many agents run at
once is set by `[limits]` instead.

- There is at most one `ship` stage, it is the last stage, and the pipeline
  uses `workspace = "worktree"`.
- `[pipeline.ship]`, when present, needs `workspace = "worktree"` and no
  `ship` stage beside it. Its `stage` is a `work`, `review` or `test` stage
  with one agent, and no `work` or `team` stage follows it, because the
  record names the commits that ship.
- There is at most one `propose` stage, and it is the first stage.
- `propose` and `report` stages need `workspace = "worktree"` or
  `"scratch"`: they write their pages under `.archon/reports/` in the
  workspace.
- `workspace = "worktree"` requires `requires_repo = true`.
- `[pipeline.review]`, when present, names a `work` stage. Its `level` is
  `none`, `standard` or `strict`.
- `timeout_minutes` is deprecated and stops nothing; it still parses, between
  1 and 43200 (30 days), so older pipeline files load, as does an item's
  `stage_timeouts` (`enqueue`, `update_item`, `steer_item`). A stage has no
  wall-clock limit: Archon's hang guard (`[limits] hang_minutes`, 30 by
  default, see configuration.md) stops it only when none of its agents has
  shown progress for that long, and the contract says so in its "Hang
  guard" section. An item `deadline` (its caller's wall limit, ARCHITECTURE
  "Item deadline") still binds: the contract then names it, and reserves
  the window's last fifth, at least 10 minutes and never over half of it,
  for final verification, review and hand-off; the daemon's deadline
  warning comes as that reserve begins.
- Every `{{placeholder}}` in a prompt is a known variable (see below). The
  `team.*` variables are only allowed in a team stage's prompt.

### Delegation

A stage agent can delegate when its stage sets `allow_delegation = true`
or its item runs with `tools = "yolo"`. Otherwise it is a leaf and has no
`delegate` tool. Delegation changes nothing about Archon's own tools: a
guarded stage still sees only messaging, and no stage agent ever sees the
tools that change the queue.

An agent that can delegate also gets the rest of Aether's tools, with
three exceptions that Archon hides from every stage agent:
`create_schedule`, `update_schedule` and `list_schedules`. A schedule
would start agents after the stage has ended, outside the run. In a
`repo-readonly` workspace `integrate_workspace` is hidden too.

A child inherits none of its parent's instructions: Aether gives it only
the `objective` and `instructions` passed to `delegate`. Neither the stage
contract nor your stage prompt reaches it. Archon therefore adds a
`## Delegation` section to the contract of every agent that can delegate,
by either route. It says to:

- let a child delegate once more when its part splits further, telling it
  to pass `leaf: true` for its own children, and pass `leaf: true` for a
  child that should not. The watchdog cancels an agent a third level down.
  That is the default depth of 2; `[limits] max_delegation_depth` (1 to 4)
  changes it, and the section says what the configured depth allows;
- give a child that edits its own copy (`workspace_mode: "isolated"`) and
  bring back only accepted changes with `integrate_workspace`, while a
  child that only reads shares the stage's workspace. In a read-only
  workspace every child shares it and only reads;
- choose each child's model and effort within the model policy that
  applies to the item, which the section states in words. The watchdog
  cancels a child outside it;
- unless `[models] effort_sizing = false`, size each child's effort to its
  own task by the effort rubric, from `low` for lookups and mechanical edits
  up to `x_high` for hard reasoning, the cheapest that fits;
- wait for every child or cancel it before finishing;
- delegate a new child for a second look, because a finished one cannot
  be asked again;
- hand a child what the stage agent already holds instead of having it read
  again, never the conversation, and hand a reviewer the exact base and head
  commits, the changed paths, the checks run with their results and the
  commit they ran on, the known risks and the repository guidance;
- state, in every child's `instructions`, the rules for its role: stay in
  the workspace it is given and keep off other worktrees and the
  operator's checkout, do not push, never override the git identity, ask
  the operator nothing, and read only for a reviewer and for every child
  of a read-only stage.

A stage prompt that delegates should name any further constraint its
children must be given, as `adaptive`'s `build.md` does.

**Peer messaging.** The contract of a lead that may start workers states the
lead's own model and tier beside the worker models allowed, and offers, as the
lead's choice and never a requirement, to let its builders talk. The lead then
puts the same Team coordination rules a team role gets into each builder's
instructions and sends each builder a roster message (role, Aether agent id,
worktree and branch, owned paths) with Aether's `send_message`. Aether lets a
delegated agent message its parent's subtree, its peers included, and builders
can also find peers with `list_peers`. The lead's `complete_task` structured
data carries a `builders` record,
`{"started": <n, 0 when alone>, "roster": <bool>, "peer_messages": <n reported by builders, or null when unknown>}`,
and its summary says the same in one line. A lead whose plan permits no
builder is still told its own model and tier and records `started: 0`.
`[limits] peer_messaging = false` in Archon's global config omits the offer and
the roster guidance (see [configuration](configuration.md#structural-limits));
workers may still be started, and the `builders` record asks for what happened
in the same words either way, so both arms report alike.

**When the stage ends.** Aether does not stop an agent's children when
the agent completes or fails its task. Archon does: once a stage agent
that could delegate has settled and its own turn has ended (or 60 seconds
have passed), Archon cancels it, which asks every agent still running
beneath it to stop. Aether stops them cooperatively, so Archon then waits
until Aether holds none of them as running. The run's next stage, the
delivery archond makes, or the replacement of a failed agent, starts only
after that. The stop is stored
before the stage settles, so it survives a daemon restart, and it stays
owed while Aether is unreachable. If the agents have not ended two
minutes after the cancel, a blocker names them; the item keeps waiting
and goes on by itself once they end.

Aether's isolated workspaces are Git worktrees sharing the repository's
object store. Their snapshot includes tracked and non-ignored untracked
files; ignored build outputs and caches are not copied. Large source
trees, unignored artifacts and child builds still consume disk, so keep
outputs ignored and size concurrency to the work and the machine.
Aether's daemon keeps these worktrees beside its database, outside the
source repository; Archon has no setting for it.

### A declared review

The `review` autonomy knob normally follows a pipeline's gates, not its
reviewer count: a gated `review` or `test` stage makes it `standard`, both
make it `strict` (`refactor` is `strict` with one reviewer), and a pipeline
with neither runs at `none`. A pipeline whose review happens inside one
agent's stage has no such gate, so it declares the review instead:

```toml
[pipeline.review]
level = "standard"
stage = "build"
```

A `model_plan` (and `model_reasons`) may name the reviewers with the key
`<stage>.review`, here `build.review`: up to three `{model, effort}` entries, the
reviewers taking them in turn. Delegate with role exactly `reviewer`
(case-insensitive): Archon cancels such a child on any other model and, under
1.6.3's floor rule (`effort_sizing = false`), below the planned effort or with
missing or unrecognised effort; under the rubric the planned effort is the
reviewer's default. The model policy's `max_effort` is the only ceiling. Without the key the
lead is told to use a model the item's policy allows other than its own, or
its own when the policy allows no other.
Archon refuses the key at `enqueue` and `update_item` when the named stage
does not hold the review or delegates no reviewers at the item's review level,
and refuses a reviewer the model policy denies or puts over its `max_effort`
there, at `steer_item` and again at dispatch.

A delegating lead's workers (every child but a reviewer) are bounded too.
The pipeline declares their default, and an item's `model_plan` may replace
it with up to four `{model|tier, effort}` choices under `<stage>.workers`
(and say why in `model_reasons`, an effort above the default needing it).
A user pipeline whose `[pipeline]` sets `alone = true` takes no
`[pipeline.workers]`: its leads start no worker whatever `<stage>.workers`
names, and their contract offers them only the reviewers they owe. No
built-in sets it.

```toml
[pipeline.workers]
tier = "balanced"     # any model of this tier
effort = "medium"     # the default and the cap
max_parallel = 2      # optional, 1 to 8
```

Archon sends the result to the lead's Aether agent as its
`config.delegation_policy`: `{workers: [{model|tier, effort}], default_tier,
max_effort, max_parallel, exempt_roles, exempt_models}`. When the stage owes
reviewers, `exempt_roles` is `["reviewer"]` and `exempt_models` the models
the contract names for them: a child with that role is not held to
`workers`, may run on those models, and on any other is held to the lead's
tier. Aether's `delegate` refuses a child outside it, and Archon's
delegation watchdog cancels a reviewer on a model outside `exempt_models`,
so a lead cannot pass a clone of its own model off as a reviewer. A named
reviewer the model policy has since denied is left out of `exempt_models`.
The policy sent is narrowed to the model policy in force at the spawn, and
`get_item` shows it so: each effort is capped at `[models] max_effort`, a
denied planned model is dropped, and a tier is kept whole only under an open
policy with a catalog model of it; otherwise it becomes the permitted
catalog model `resolve` picks at or below it, or is dropped when the catalog
cannot place one. The contract's worker rule lists exactly what is sent.

With no planned worker left (an empty catalog after a failed refresh, a
restrictive allow or deny list, a lead the catalog does not rank), the
workers fail closed and the review does not: the lead still spawns, with its
reviewer exemptions, under the narrowest policy, which is one worker at a
time (`max_parallel = 1`) at effort low on the cheapest permitted catalog
model other than the lead's own. Aether reads an empty `workers` as its
tier rule, not as "none", so with no such model the lead is sent
`workers = []` capped the same way with `default_tier = "fast"`, told to
work alone, and Archon's delegation watchdog cancels any child of it but a
reviewer as it spawns. The lead's own model is never the fallback. Either way Archon records a stage note, shown by `get_item`:
`no permitted worker model resolved (<cause>); the lead works alone` (or the
one worker it may use). The stage is neither deferred nor failed.

An explicitly present but empty `<stage>.workers` list (`"build.workers": []`)
forbids workers outright: the lead is sent the same works-alone policy
(`workers = []`, `default_tier = "fast"`, effort low, `max_parallel = 1`) with
its reviewer exemptions, its contract reads "no workers: you work alone;
delegate only the reviewers this contract asks for", and the delegation
watchdog cancels any child of it but a reviewer as it spawns. No stage note is
recorded, as nothing was narrowed. This is how an operator's "no sub-agents"
constraint in a brief is enforced at delegation rather than left as prose; an
absent key keeps the pipeline default.

A lead's brief to a child is its own summary of the request, so Archon also
sends every child delegated beneath a running stage the item's request
verbatim, as an Archon note once it sees the child created and the delegation
policy admits it (Aether folds it into the child's running turn); a child the
policy refuses is cancelled, and Archon sends it nothing (a preamble Aether
prepends as it creates the child, below, comes before Archon can check it). The note puts the brief's exact
bytes between `<<<ARCHON ITEM REQUEST: BEGIN>>>` and
`<<<ARCHON ITEM REQUEST: END>>>` lines. Past 16 KiB it is cut on a character
boundary, followed by one line giving the bytes omitted and the path of
`.archon/reports/request-<item>-<digest>.txt` in the run's worktree, which
holds it whole. The file is named by the request's content (the first 16 hex
digits of its SHA-256), so no amendment rewrites the text a child was pointed
at, and a path holding a control character is quoted with it escaped, so the
pointer stays one line. When that file cannot be written no note is sent: the
stage's lead is warned to pass the request on itself, and the child is briefed
by a later pass. A child with role `reviewer` is also told to check each
stated requirement against the change; children read the documents the brief
names themselves. A child's note is frozen at its first attempt, before the
file it points at is first written: every retry, and any attempt racing it,
sends that same text under the one idempotency key
`child-brief:<stage run>:<child>` earlier builds used too, so Aether takes a
repeat for the first and a child never gets two versions of the request. The
stage run in the key is the one that froze the note: a lead resumed warm runs
under a new stage run, and each child it delegated keeps its note and key. A
child whose note was first tried before an amendment keeps the request as it
was then, as a child briefed then does, even when that first try failed to
write the file, and each retry writes that request's file again, so the
pointer never names a file that went missing. A note an earlier build sent under
that key with other text, such as an older file pointer, is refused as another
message, and the lead is warned though the child holds that note. Archon records,
per stage run that froze its note, each child the note reached and sends a
recorded child nothing more; it never reads a child's instructions to guess whether it holds the
brief. Every admitted child's brief stays pending in the store until it is
settled, whatever became of the event that announced it, written with the
record that the policy admitted it: a child created
before Archon records its stage's spawn reply is briefed once the stage runs,
and a delivery that fails is retried every dispatch pass without holding back
any other child. Archon briefs a child only on a record that the policy
admitted it; a pending child an earlier archond recorded without one, as an
interrupted adoption leaves it, is sent nothing, and `get_stage` says so. A
note Aether refuses is skipped only for a child Aether
reports ended or no longer knows; for any other, the stage's lead is warned to
pass the request on itself (the operator, when the lead refuses that too).
Each such warning is recorded beneath its stage run, and as owed, before the
lead is asked, so `get_stage` shows it whatever becomes of the lead's note.
Every dispatch pass delivers each warning still owed, to the lead or, once
the lead refuses it, to the operator, and settles it only once delivered, so
it reaches one of them at least once, even after a restart. The operator is
told each text a warning comes to hold, not only its first, and each text
stays owed, keyed by its digest, until it is delivered. Each
work stage's contract puts the request's explicit constraints (process, scope,
"no sub-agents", file or tool limits) above the stage's default process.

When Aether advertises the `child_preamble` feature, a lead that may delegate
is created with that same text, framed alike, as its `config.child_preamble`.
Aether prepends it, delimited, to the instructions of every child the lead
delegates and of their descendants, so each starts with the request rather than
receiving it later. Aether refuses a preamble over 16 KiB, so here the cut
leaves room for the framing and keeps the whole within it, with the same
omitted-bytes line naming the same content-named file; while that file cannot
be written, the lead is not created, and its create is retried as a failed one
is, rather than point at the item as later amended. Such a lead's children get
no note with the request; a `reviewer` is sent only its order to check each
requirement. Reviewers get the blocking rule from the lead's issued contract,
including the earlier rule for leads issued before blockers needed a probe.
Archon counts on the preamble only while it still holds the very
connection to Aether, with the feature, that the lead's create first went out
on and was answered on; Aether restarting drops that connection. A child seen
after any reconnect or restart of Aether or Archon, under a lead recovered
on a later connection, or under one whose create an earlier build sent, gets
the note above, since Archon cannot tell which Aether created it; at worst it holds the request twice. A workspace path so long that the pointer leaves the request no
room in the preamble creates the lead without one, shown by `get_stage`, and
its children get the note. Once the item's brief is amended, a child created after it gets
the current request as the note above, since its preamble holds the earlier
one. Against an Aether without the feature, every child gets the note as
above, a preamble lead's too: such an Aether prepends no preamble.

A lead's create is frozen with its preamble and replayed unchanged. When the
Aether it goes out to lacks the feature, as after a downgrade, Archon recovers
the lead an earlier try of that create left, with its preamble; sends the
create without the preamble, under the same key, only when no try of it ever
left Archon; and otherwise holds the stage, which `get_stage` shows, until the
earlier create lands or an Aether with the feature takes it again. That
Aether lacking lean host context too changes neither: the held create keeps
its frozen context, a lead it left is recorded with it, and it stays held
until an Aether with both features takes it. The create sent without the
preamble is replayed alike: once it may have left Archon, it is never sent
again with another host context; Archon recovers the lead it left, recorded
with its saved context, or holds the stage until an Aether with that context
takes it unchanged. A changed
create never goes out beside one that may still land; the one exception is
older than this hold: when the catalog no longer lists the frozen create's
model, its stage is replaced as for any such create.

Such a pipeline takes its review level from the item, not from its
manifest. An item's `review` knob chooses `none`, `standard` or `strict`,
and the stage delegates that many independent reviewers:

| Level | Reviewers the stage delegates to |
| --- | --- |
| `none` | 0 |
| `standard` | 1 |
| `strict` | 3, each working alone |

Reviewers, delegated ones and a review stage's own, try mutants and repros
in throwaway copies under `<data>/experiments/<item>`. Archon creates that
directory before the stage starts and deletes it once the item settled and
all its agents have stopped. Each experiment runs under one `timeout 30s`,
or `timeout 120s` when it compiles, and a timeout is inconclusive: a slow
build is no finding, and no proof that a mutant was caught.

An item that leaves `review` out gets the declared `level`, raised to the
operator's ceiling when the ceiling asks for more. The ceiling still bounds
what an item may ask for ([Autonomy levels](guide.md#autonomy-levels)).
`adaptive` declares `standard` and `direct` declares `none`. A pipeline that
reviews in gated stages of its own keeps the level those stages run, and an
item that asks it for another is refused with the pipelines that take one.

`stage` must be a `work` stage. When the level asks for reviewers the stage
agent may delegate, whatever `allow_delegation` says, because its reviewers
are agents it delegates to. At `none` it delegates only if the stage allows
it otherwise.

Archon holds the stage to the level. Its contract gains a
`## Review on record` section. The lead must copy the completion requirement
into each reviewer's instructions: call Aether's `complete_task` with a concise
`summary` and the verdict object in the tool's `structured` argument. Each
reviewer gives its own verdict on the commits it read, where `base` is the
commit its diff starts from
(the merge base for the whole change, or an earlier reviewer's head for a
delta read). Only the first whole-change read takes as many reviewers as the
level asks. After a fix the contract asks for one new reviewer that reads
only the fix (`base` at the head the failed review read), given the fix
commits and the open findings, and verifies each is fixed with no
regression; no new whole-change read at the new head is owed. A reviewer
still reading finishes before the lead edits, so its pass can anchor a
delta:

```json
{"verdict": "pass", "head": "<commit>", "base": "<commit>", "findings": []}
```

Each finding is marked `"blocking": true` or `false`. Blocking findings are
correctness bugs, security or safety issues, failing or missing tests for
changed behaviour, and broken documented behaviour; a brief may narrow or
extend the class. On whole-change reads, ground each new blocker in a
verbatim `citation` from the request or the applicable spec or doc, with its
path. Give a rerunnable `probe` with `command`, `expected`, and `observed`,
all filled. For a defect provable by inspection, the code `path`, positive
`line`, and verbatim `quote` in `evidence` can stand in for a probe if the
issued contract allows it. The gate records unsupported blockers as
follow-ups. A re-review can uphold an earlier blocker by ID and retain its
proof. Any other finding under the same ID is new. The lead sizes reviewers
by risk within the effort policy set out in the contract and reports
follow-ups in its summary and `pr.body`.

A `pass` with a supported blocker is refused. A `fail` counts as a review
round when it has a blocker. A `fail` whose blockers all became follow-ups
passes with those findings, including when a re-review lists only new test
gaps.
A `verdict` (or `result`, `status`) that is exactly
`approve_with_nonblocking_finding(s)` or `pass_with_nonblocking_finding(s)`
reads as `pass`, with every rule of a pass: it needs its `head`, and a
blocking finding beside it refuses it. A `VERDICT:` line or prose saying so
is not read.

When a reviewer the lead delegated with role `reviewer` completes with a
result that is no verdict Archon reads, archond interrupts the lead's turn
and sends it one note: why the result does not count, and the exact shape a
new reviewer must return, for the lead to delegate in its place (a finished
agent cannot be asked again). Each reviewer gets one note and a stage
attempt at most two; the gate still judges the record as before.

For providers that auto-complete a task from final text, Archon also accepts
this object as the entire `summary` when `structured` states no verdict, or the
`complete_task` arguments `{"summary": "...", "structured": {...}}` written
out as that summary, or this object opening the summary on lines of its own
at column 0 followed by text, as long as that text holds no fenced block and
no `{` and does not open with `[`, its final `VERDICT:` line (if any) agrees, and nothing
else in it takes a pass back as text after a pass line would. A `head` or
`base` the JSON leaves out or null comes from a `structured` without a
verdict, else from the summary's `head:`/`base:` lines. A reviewer that
cannot set `structured` is told to make the object its whole summary.
A `VERDICT: PASS|FAIL` line beside `head:` and
`base:` lines (a `structured` without a verdict may give these instead; a
line in a fence, a quote or nested in a list is an example). A verdict,
`structured` or not, is refused when its `structured` fields, the summary's
JSON or any of its top-level `head:`/`base:` lines name different commits.
JSON that states no `verdict`, such as a test report, leaves the
`VERDICT:` line to decide. A
`structured` that states a verdict takes precedence, even if invalid, but
a structured pass is refused when the summary's final `VERDICT:` line or
its JSON verdict does not pass too. The
verdict word is read as stage gates read it (see "The stage contract"). Prose,
and a `VERDICT:` line with no commit it read, do not count as a delegated
review.

The stage agent's `complete_task` names the agent id `delegate`
returned for each reviewer the pass rests on, including a failed one whose
findings it fixed:

```json
{"review": {"verdict": "pass", "reviewers": ["<agent id>", "…"]}}
```

When the object is missing, the verdict is anything else, or the pass names
fewer reviewers than the level asks for, Archon fails the run at that stage
and nothing ships. A record that is broken rather than refused gets one
repair turn first. Broken means a result without `structured`, a pass that
names no reviewer, or a record whose refusal a rewrite alone answers (a
missing `pr`, an empty `pr.body`, a short commit hash): finished, reviewed
work is not lost to a record-format slip. The stage is entered once more with
the refusal quoted.
The reviewers it then names are checked as above, so they must be agents it
delegated itself with role `reviewer`. A lead stopped by a record refusal
can reuse an independently verified pass in the repair turn when the
reviewed head is still checked out and the worktree has no pending tracked
changes or non-ignored untracked product files. Untracked files under
`.archon/evidence/` and `.archon/reports/` are allowed. An explicit
`FAIL` still fails the run. The repair attempt is marked as one on its stage run: a
second broken record fails the run, with no fix loop, as does an invalid
ship record on that attempt, and a kept agent is not asked for its record
again. Where `[review] auto_repair` is on, the
item's one automatic retry may still follow that failed run. In a stage that
owes a record, a fail verdict in `structured` or in the summary's last
`VERDICT:` line fails the stage as sent, with or without a gate. Other
operator blockers and escalations end the stage as reported. When a resumed agent
writes more after its record block, its whole reply is its summary. A stage
whose outcome was recorded before repair turns existed keeps the decision
taken then. At `none` the contract tells the agent to delegate no
reviewer and record no review.

A pass is not taken on the agent's word. As the stage ends, Archon lists
the agents it delegated to (one Aether call) and reads the task result of
each one named. Every named agent must be a different direct child that
completed with a verdict; a builder or researcher that returned none is not
a reviewer. Archon then holds the verdicts to the run branch: as many
reviewers as the level asks for must have read the whole change on the
branch, each a pass that holds or a fail that was answered, and at least one
named pass must have read the branch head itself, whole or as a delta (a
delta from its own head read nothing and is refused). A pass of
an earlier head holds beside it while passing reviewers
read every commit after it, and it anchors a delta from there. A fail never counts as a pass, and it
stands until a pass that holds read past it, or a later reviewer read past it and
failed in turn, and that fail was answered: a fix of a fix is reviewed as a
delta too. A verdict on a commit the branch no
longer holds (the agent amended or rebased it away) is superseded: it is
left out rather than failing the run, and a superseded fail stands until
the counted passes read the whole change. When a named delta read starts
at a commit no named reviewer read the change up to, Archon looks through
the other reviewers the agent delegated to that completed with a verdict on
a commit the branch holds; any of these that anchor it are held to the same
rules (their fails stand until answered) but never count toward the level,
and are recorded as `review.implicit_reviewer_agents`. It does so only when
the agent ran no other attempt of the run, once every reviewer it delegated
to has ended (wait for or cancel one still running before completing), and
when Aether shows each of their results. A fail by any reviewer of the
attempt stands even when the record leaves that reviewer out: the review is
refused until a pass that holds read past it, and only a resumed agent's
earlier attempts' reviewers are not read. When the stage also writes the ship
record, the branch head must hold the record's `tree`. The record names
the named passes and the named whole-change fails they answered, so the lead
names every reviewer coverage rests on. With no pass of the head, fewer
whole-change reads than the level asks for, or a record that would name
fewer, the precheck identifies the missing evidence and the next review.
Archon can use a later completed pass at the branch head if it verifies the
required coverage. A stage that completes before any required review ran
gets one repair turn to run it.

Standard review admits one active reviewer and one successor after a fix.
Give the successor the open finding IDs and the fix delta. A reviewer checks
its verdict before completing and reports open blockers with a fail. Every
finding on a pass must explicitly set `"blocking": false`. Report paths
relative to the repository, in `path`, and put line numbers in `line`. A pass
can confirm a fix by ID. If it omits the ID, Archon resolves the blocker only
when the pass reviewed a retained commit that carries the ID's `Review-Fix`
trailer and changes the finding's recorded path. A later edit to the fixed
area before delivery requires explicit confirmation, even if another edit
restores the fix. When approval used a trailer, delivery requires the exact
reviewed commit. An explicit `"status": "open"` prevents inference.
A re-raised finding needs evidence of a fix after its latest listing. A
same-branch retry gets the finding IDs the delivery gate held open.

A review loop is capped. A round is a commit a reviewer of the lead failed
with a blocking finding, parallel reviewers of one head being one round. At
the third failed round in one stage attempt, Archon needs commits with a
`Review-Fix` trailer for every open blocker and one confirmation of the
exact fix delta. It can use an already-started confirmation that passes the
final fixes and explicitly settles each blocker. If confirmation fails or
the capped wait expires, Archon fails the stage with an `ESCALATE:` error
that lists the open blocking findings (the
last round's, each with its place and remedy, then those only earlier rounds
listed) and names the reviewers whose results hold them in full: the run ends
and the orchestrator reshapes or retries the item. The stop is marked before
the cancel goes out, so a lead that settles first, an unanswered cancel the
sweep retries, or a stall the watchdog finds meanwhile all end in that
escalation. Each count rereads every settled child of the stage attempt that
it has not read, so a failed round whose event was missed still counts, at
the next reviewer's event or at the lead's completion; a resumed lead's
attempt holds only the children delegated after it resumed. A result Aether
cannot show yet is retried, never skipped, and the rounds keep the order
Aether created their reviewers in, so the latest is the last created.
Archon records the named reviewers whose passes hold as `review.reviewer_agents` and the models
Aether ran them on as `review.reviewer_models`, replacing anything the
agent wrote there.

On a pass Archon appends `REVIEW: pass, by <model> (agent <id>), …` as the
last line of the stage summary, and at `none`
`REVIEW: none, as this item's review level asks`. Later stages receive that
line, and it goes into the pull request body.

A pipeline of your own that still ends in a `ship` stage may also record
`{"review": {"verdict": "skipped", "reason": "…"}}` at `standard`, for its
ship agent to judge. Where archond ships there is no agent to judge a skip,
so only a pass counts: set the item's review level to `none` instead.

### Shipping

A pipeline that changes a repository ends by shipping: in ship mode `pr`
the run branch is pushed and a pull request opened, and in `local` the
commits stay on the run branch. No agent does this. The pipeline names the
stage whose result says what to ship, and archond delivers it:

```toml
[pipeline.ship]
stage = "fix"
```

That stage's contract gains a `## Ship record` section and a `## Risk
level` section with the risk rubric, and its `complete_task` carries the
record beside anything else it returns:

```json
{"commit": "<git rev-parse HEAD>",
 "tree": "<git rev-parse HEAD^{tree}>",
 "checks": ["cargo test", "cargo clippy"],
 "pr": {"title": "<one line>",
        "summary": "<what changed at a high level: before, now; terse>",
        "body": "<the technical detail: approach, files, checks and results>"},
 "risk": {"level": "medium", "why": "<the evidence>"},
 "evidence": [{"kind": "screenshot", "caption": "Queue screen",
               "before": ".archon/evidence/before.png", "after": "https://…"},
              {"kind": "table", "caption": "p50 render",
               "columns": ["", "before", "after"], "rows": [["ms", "31", "24"]]},
              {"kind": "output", "caption": "cargo test", "text": "…"}]}
```

A pass without a readable record fails the run at that stage, after one
repair turn when its record is broken. Stages after
it (reviews, tests) verify that tree and commit nothing more. The `risk` key
is the level archond labels the pull request with (see
[risk labels](guide.md#risk-labels)); a missing or invalid one never fails
the stage, and the label is then `high`. A review stage after the record
stage is asked for a `risk` call of its own, which stands when it passes.

The pull request body opens with `Risk level: <level>` and `pr.summary`
under "What changed", then an Evidence section, then `pr.body` under
"Technical detail", and the Risk section folded at its foot. `evidence`
shows the outcome, before and after where possible: `screenshot` entries
(an `https://` link or an image file under `.archon/evidence/` or
`.archon/reports/`, which archond uploads), `table` entries for numbers and
`output` entries for behaviour. A change with nothing to show gives
`"evidence": {"none": "<why>"}`, and the body says "No before/after
evidence: <why>". Neither key fails the stage: a missing summary or
evidence, and an entry archond cannot show, are said in the body, with why
(see [risk labels](guide.md#risk-labels)).

Once every stage has passed, archond checks the run worktree and refuses
the delivery when any of this does not hold:

- the worktree is the one git registered for the run, on the run branch;
- no tracked file has an uncommitted change;
- `HEAD^{tree}` is the recorded `tree`, so nothing changed after the stage
  verified it and its reviewers read it;
- the branch has a commit beyond its base;
- every commit the run adds was made under the repository's git identity,
  as `archon repo add` or `archon repo set` last recorded it.

The base is the repository's base branch, or the branch of the item this
one is stacked on when its start recorded one. In `pr` mode archond then
pushes the branch to `origin`, never forced and with no repository hook,
and looks up the open pull request of the branch with `gh`. It opens one
only when GitHub lists none, and an open one is reused, and moved onto the
base when it is for another branch. The body is the record's, then the
`REVIEW:` line, the summaries of the stages that passed after the record
stage under `## Review and verification`, the change report's summary under
`## Change report`, and the item's id. With `merge = auto` archond asks
GitHub to merge when the checks allow; a refusal of that is reported and
fails nothing. A member of an atomic initiative is opened as a draft and is
never handed to auto-merge: archond readies the drafts together once every
member passed, and you merge them.

The run's summary ends `SHIPPED: <url> (commit <sha>)`, or
`SHIPPED: commit <sha> on the run branch` in `local` mode. An item queued
`onto` an existing pull request is pushed onto that pull request's branch by
fast-forward instead, and ends `SHIPPED: updated #<n> to <sha> (<url>)`. A refused
delivery fails the item as `stage ship: <why>`, and names what to change:
the dirty paths, the commits under another identity, the remote branch that
holds other commits. What only a person can fix (no `origin`, a lapsed
`gh` login, a protected branch) fails as `stage ship: BLOCKED: …`. A
failure another try may pass, such as the network or GitHub, is tried five
times, 15 seconds apart at first and doubling.

Delivery survives a daemon restart. Its outcome is stored before the run
finishes, and one that was interrupted is repeated: pushing what `origin`
has pushes nothing, and the pull request GitHub lists is found again, so
there is never a second one.

**A `ship` stage of your own.** A pipeline may still end in one
`kind = "ship"` stage instead, whose agent pushes and opens the pull
request; archond then only verifies the pull request it names. Such a
pipeline declares no `[pipeline.ship]`. Every built-in pipeline ships
through archond: it costs no agent, no tokens and a few seconds.

## How a run moves

The run state machine is `RunDriver` in `crates/archon-pipeline`:

1. **Spawn.** Entering a stage starts `fan_out` agents. Each gets the rendered
   stage prompt as its task, plus the stage contract (below) as its
   instructions. The model and effort for each agent come from the item's
   `model_plan`: what the orchestrator chose, and Archon's default for every
   stage it left out (see the worked example). When the plan lists fewer
   choices than slots, Archon cycles through them.
2. **Wait.** Nothing is decided until every agent of the stage has finished.
3. **Gate.**
   - `none`: the stage passes when every agent completed. A failed, timed-out
     or cancelled agent fails it. Only for stages without a verdict: `review`
     and `test` stages must gate.
   - `all_pass`: every agent must return verdict `pass`.
   - `majority`: more than half must pass (2 of 3, 3 of 5, and 2 of 2).
   - `any`: at least one must pass.

   A missing or unreadable verdict counts as `fail`, and so does an agent
   that failed, timed out or was cancelled.
4. **Advance.** When a stage passes, the next stage starts. After the last
   stage, a pipeline with `[pipeline.ship]` is delivered by archond (see
   "Shipping") and succeeds once that is done; any other run succeeds at
   once. Its summary is the last stage's summaries joined, and for a
   delivered run a final `SHIPPED:` line with the pull request or commit.
5. **Loop.** When a stage fails and has `on_fail`, and that stage has looped
   fewer than `max_loops` times, the run goes back to the `goto` stage. That
   stage's next attempt receives the failing agents' summaries and findings
   as `{{feedback}}`. A prompt that does not show `{{feedback}}` gets it
   appended under `## Feedback to address`, so feedback is never lost. Each
   stage counts its own loops. When the loops run out, or the stage has no
   `on_fail`, the run fails at that stage. With `on_fail.when =
   "environment_finding"` the stage loops only when an agent's verdict reads
   as `fail` and its findings list one with `"fault": "environment"`; any
   other failure (a fail naming only the product, a verdict Archon cannot
   read whatever its findings say, a timeout, a crash) fails the run at that
   stage, and the error says the `goto` stage was not re-run. The findings
   are those of the verdict that settled: a restated verdict's, when it
   stands over the completed result. The built-in end-to-end pipelines use
   it, because their `setup` stage can only fix the environment.
6. **Blocked.** An agent that fails with an error starting `BLOCKED:` ends
   the run immediately. There is no loop, its live siblings are cancelled, and
   the operator gets a blocker in chat. Use `BLOCKED:` for "a human must act",
   such as a missing credential or an ambiguous requirement.
7. **Escalated.** An agent that fails with an error starting `ESCALATE:`
   also ends the run immediately, with no loop and its siblings cancelled.
   It means "this task does not fit this pipeline": far larger or riskier
   than the stage allows for, or better split. The item fails with
   `stage <id>: ESCALATE: <why, and the pipeline or split it recommends>`,
   and the orchestrator reads that in the item's failure and decides what
   to enqueue instead. Nothing is retried and nothing ships.
8. **Operator gate.** When the item's knobs make a passed `propose` or
   change-report stage wait for the operator, the run holds there. No agent
   runs while it waits. Approving moves on. Feedback re-runs the proposal, or
   for a change report every stage from the first `work` stage, with the
   feedback as `{{feedback}}` (appended as in step 5 when the prompt does not
   show it), at most 5 times per gate. A revision is a fresh round of work:
   every stage it re-runs starts again with its full `max_loops` fix-loop
   budget, whatever earlier rounds used. Rejecting cancels the item.

`attempt` counts how often a stage has been entered: 1 the first time, 2
after the first loop back to it, and so on. Each stage has its own count. In
`refactor`, for example, the verify stage's third attempt can lead to the
review stage's second.

Every decision is derived from the stage runs Archon has persisted, so a
daemon restart resumes a run exactly where it was.

### One agent through the fix loop

A fix attempt by a new agent starts cold: it reads the task, the
repository and its own earlier work again before it changes a line. So
Archon keeps the agent of a stage that a later stage can send back, and
resumes it.

A stage's agent is kept when the stage is `kind = "work"` with one agent
(`fan_out = 1`), some stage names it in `on_fail.goto`, and it does not
hold a [declared review](#a-declared-review). In `refactor` that is its
`refactor` stage. You declare nothing for it.

When a gate loops back (step 5), the same agent gets a message with the
findings and fixes its own work, with everything it learned still in its
context. Reviewers are never kept: each review attempt is a fresh,
independent agent. `archon queue show` shows the same agent id on every
attempt of the stage.

A resumed agent's task is already recorded, so it does not call
`complete_task` again: it ends its turn with its summary, or with a
message that starts `FAILED:` or `BLOCKED:`. Your stage prompt is not
rendered again for a resumed attempt, so the agent is told only the
findings and how to hand in. `{{attempt}}` and `{{feedback}}` in the
prompt matter for the fallback below.

A fresh agent takes the attempt instead, with the rendered prompt, the
findings as `{{feedback}}` and a digest of the last attempt, when the kept
one cannot go on: it is gone or Aether refuses it the message, a steer
changed the stage's model or effort, or the stage is re-entered without
findings. The kept agent is stopped first, so two agents never share the
worktree.

### Steering a run

The operator (`archon queue steer`) and the orchestrator (`steer_item`) can
change an item while it runs, without cancelling it: add a note to the
brief, change a stage's model, effort, budget or deadline, abort the
running stage and retry it, skip it or go to another stage, and change the
stages that have not started by inserting one from any pipeline, removing
one, or switching to another pipeline's remaining stages. A stage that
started keeps its shape. The [user guide](guide.md#steering-an-item) lists
every option.

What this means for a pipeline you write:

- An aborted stage is not judged, so its `gate` and `on_fail` do not apply
  to that attempt. `goto` back gives the stages it re-runs their full
  `max_loops` again.
- A later stage whose prompt reads `{{previous.<id>.summary}}` of a skipped
  or removed stage gets a line saying the stage was skipped by a steer.
- An inserted stage keeps its own `kind`, `gate`, `fan_out` and `on_fail`;
  when its id is taken in the run, it gets a numbered one (`test-2`). Its
  `on_fail.goto` must name a stage of the run.
- A switch needs the same `workspace`, and a team stage needs a run that
  was started with team worktrees.

## Team stages

A `team` stage runs one agent per role, in parallel. Each role writes in a
git worktree of its own, and when every role passed, Archon merges the
roles' branches onto the run branch. The run still ships one pull request.

- **Layout.** A pipeline with a team stage lays its run out as
  `<worktrees>/<repo>/<item>/main` (the run worktree, where every other
  stage works) and `<worktrees>/<repo>/<item>/<stage>-<role>` for each
  role, beside it and never inside it. The run's Aether node is scoped to
  `<item>`, so it covers both. Pipelines without a team stage keep the
  single `<item>` worktree. An item whose `<item>` directory already holds
  such a worktree cannot start a team pipeline until it is removed, and
  the other way round.
- **Branches.** Each attempt of a role works on
  `<run branch>--<role>-<run8>-a<attempt>`, where `<run8>` is the tail of
  the run id, forked from the run branch as it is when the attempt starts.
  A retried item's new run therefore forks new branches too. A retried
  agent reuses its worktree as is. A new attempt switches the worktree to
  the new branch. First, a rebase, cherry-pick, revert, bisect, `git am` or
  merge the previous attempt left in progress is ended without touching
  its files, whatever it left uncommitted is committed onto that attempt's
  branch, and a detached `HEAD` is kept as `refs/archon/saved/<commit>`.
  If the role checked out a branch that is not one of its own, such as
  `main`, that branch never moves: the work is committed on a detached
  `HEAD` and kept the same way. That work is kept but never merged. An
  attempt's branch that already exists is reused only when it holds the
  run branch; one that does not is not this run's, and the slot fails
  naming it. A role's worktree deleted by hand is added again, and its
  git directory (index, reflogs, the git directories of submodules added
  in it) is moved to `<repo>/.git/archon-set-aside/<name>-<n>` rather than
  deleted, a detached `HEAD` kept as above, and posted to the run's
  progress.
- **Roles from a plan.** A team stage with `roles_from` has no roles in
  the file: the swarm plan its planner stage commits gives them, one per
  task, each with its task as its role prompt (see "Team stages and swarm plans"), and
  no hand-off from earlier stages.
  At enqueue it counts as two roles against the caps; the plan is held to
  them when it is checked.
- **Admission.** A team stage's roles start together or not at all: the
  dispatcher admits every role's agent at once, or waits. While it waits,
  other work under the caps it waits on (the global cap, its repository's
  or its pipeline's) waits behind it, so smaller work cannot starve it;
  work under other caps still starts. Review and report fan-outs are
  still admitted partially. An item whose pipeline has a team stage with
  more roles than `max_parallel_agents`, the repository's `max_per_repo`
  or the pipeline's `max_per_pipeline` allow is refused at enqueue and at
  retry, naming the stage, its role count and the cap. A pipeline with a
  team stage needs `max_parallel_agents` (and `max_per_repo`,
  `max_per_pipeline`) of at least 2, or it is refused at enqueue with that
  setting named. If the caps are
  lowered below a team's size afterwards, it waits without holding back
  other work, and the operator gets one blocker naming the team stage (or
  the queued item whose first stage it is), its size and the cap.
- **Roster.** Once every role of an attempt has an agent, Archon sends
  each running role one Aether message, the roster:

  ```text
  Archon team roster v1 for team stage `build` attempt 1. You are role `api`.

  - `api`: agent `agt_…`, worktree `<item>/build-api`, branch `<run branch>--api-…-a1`
  - `ui`: agent `agt_…`, worktree `<item>/build-ui`, branch `<run branch>--ui-…-a1`

  Message a peer with Aether's `send_message` and its agent id. This roster
  supersedes any earlier version.
  ```

  The version starts at 1 and grows by one each time a role's agent is
  replaced (after an infrastructure failure), and the new version goes to
  every role still running; one that finished gets none. Each send is
  keyed by the recipient's stage run and the version, so a restart or a
  lost reply never delivers a version twice. A send Aether cannot take
  now is retried by the next sweep.
- **A failed role.** When a role fails, times out, is cancelled or runs
  out of budget, its siblings still running are cancelled at once, their
  agents stopped, and the reason (`cancelled because role `api` failed in
  team stage `build` attempt 1`) is recorded on each and posted to the
  run's progress, even when that failure also ends the run. Roles that already completed are left as they are. The
  stage then fails, and its feedback names the failed role, through
  `on_fail` like any failed stage. A stop Aether does not confirm is
  retried by the sweep, across restarts.
- **Commit.** Only a role's branch is merged. The contract tells each
  role to commit on its branch, to stay in its worktree and its role, and
  not to push. What a passed role left uncommitted, untracked files
  included, is committed onto its branch before the merge, as
  `archon: commit the work role <role> left uncommitted`. These commits
  run no repository hook, so they are in the pull request's history for
  review to see, and each is posted to the run's progress naming its
  files, so a stray `.env` does not go unnoticed. Repositories nested in
  the worktree and changes to tracked files inside submodules are never
  committed this way; untracked files inside a submodule, such as its
  build output, are left alone. Roles fork from the run
  branch's last commit, so the contract also
  tells the pipeline's work stages to commit on the run branch. A role
  does not start while the run worktree has uncommitted changes to tracked
  files: its slot fails with the files named, which loops through
  `on_fail` like any failed stage.
- **Merge.** The stage passes when every role completed; a failed role
  fails it as above, and nothing is merged. Archon then runs
  `git merge --no-ff` of each role's branch in `roles` order, in the run
  worktree. A branch already on the run branch is skipped, so a merge that
  a restart interrupted resumes without merging anything twice. The
  outcome is persisted before the run moves on.
- **Refusal.** A role whose worktree has another branch checked out (it
  committed elsewhere), holds an unfinished merge, rebase or other git
  operation, or holds a nested repository or changes inside a submodule,
  may have work that would not be merged. So may one holding a submodule
  whose git directory is not one `git submodule` made (a repository the
  role created in place): git would run the filters its config names, so
  Archon runs no git that enters it. In the run worktree, such a
  submodule stops the team stage with an error. Nothing more is merged then, and
  the stage fails with the reason as `{{feedback}}`, through `on_fail` as
  for a conflict. The next attempt starts from a clean branch as above.
  A role's worktree holding such a submodule, or whose `HEAD` names a
  branch with no commit (what it left belongs to no commit), is not
  switched to it but moved aside, untouched, to
  `<item>/.set-aside/<stage>-<role>-<n>`, its git directory (index,
  reflogs, and the git directories of submodules it added with
  `git submodule add`) to `<repo>/.git/archon-set-aside/<name>-<n>`, and
  the move is posted to the run's progress; the attempt starts in a fresh
  worktree. Its commits stay on the earlier branch (a detached `HEAD` is
  kept as above), and both directories are yours to inspect and remove.
  Git reuses the git directory's old name for the fresh worktree, so
  every submodule gitfile in the kept worktree that named it is pointed
  where it is kept, and each submodule git directory in it has its
  `core.worktree` pointed into the kept worktree, or removed when it
  named anything else. The kept worktree gets no `.git`: one would let
  any git you run there apply the filters a role planted. The progress
  notice says how to look at it once you have checked its submodules'
  config: `git --git-dir=<kept git directory> --work-tree=<kept worktree>
  status`. Nothing is moved when `.set-aside` or `archon-set-aside` is a
  symlink rather than a directory; the slot fails instead.
- **Conflict.** A conflicting merge is aborted and fails the stage. Its
  headline and the conflicted files become the `{{feedback}}` of the
  `on_fail` target, so an earlier stage can re-plan the split. Untracked
  files in the run worktree that a role's branch adds, or adds a file or a
  directory in the way of, count as conflicts too. Without `on_fail`, or
  when its loops are used up, the run fails. Roles merged before the
  conflict stay on the run branch. The feedback of a conflict or a refusal
  lists every role's branch, and whether it was merged, since the next
  attempt forks afresh from the run branch. Once a merge succeeded and is
  recorded, Archon deletes every role's local branch (a role worktree still
  on it is detached, and is reused by the next attempt); role branches are
  never pushed.
- **Budget.** Each role's agent gets an even share of what is left of the
  item's budget when that agent is reserved: the remainder divided by the
  number of roles. A role's agent replaced after an infrastructure failure
  gets what its predecessor left of that share.
- **Summaries.** The stage's summary joins the roles' summaries, labelled
  `[role api]`, `[role ui]`.

The merges are commits the daemon makes: no repository hook runs for
them, and they use the git identity of the daemon's user, or
`Archon <archon@localhost>` when git has none. They follow the
repository's `commit.gpgsign`, and the daemon waits for them without a
timeout, so signing must not prompt for a passphrase. A git failure other
than a conflict or a refusal fails the run as a blocker. Worker worktrees and branches stay
after the run. Worktree gc, which `archond` runs itself and `archon gc`
runs on demand, deletes their build caches after `worktrees.cache_after`,
then removes the run's worktrees (`main` and each `<stage>-<role>`,
keeping one with uncommitted changes unless `--force`) and what was set
aside for it in `<item>/.set-aside/` and `<repo>/.git/archon-set-aside/`,
once the item is terminal and older than `worktrees.gc_after` or
`--older-than`, then the `<item>` directory once that leaves it empty.
Branches stay.

A role can rewrite its worktree's `.git` file, or replace the worktree
with a symlink, to point git at another checkout. Before running git in
a role's worktree or the run worktree, Archon checks that the directory
is exactly the worktree git registered there: not a symlink, of the
item's repository, and with git's administrative directory for that
worktree and no other. Otherwise the slot, or the merge, fails without
touching anything. No repository hook runs in any git Archon runs in a
team's worktrees.

## Stage prompts and template variables

A stage prompt is Markdown and becomes the agent's task objective.
Placeholders are replaced literally. There is no logic and no escaping.
Values are inserted as-is and never scanned again, so a brief that contains
`{{` is safe. Write `{{{{` to get a literal `{{`.

| Variable | Value |
| --- | --- |
| `{{task.title}}`, `{{task.brief}}` | The queue item's title and full brief. The brief is all the agent knows about the request, so always include it. |
| `{{repo.name}}`, `{{repo.path}}` | The registry entry. Empty when there is no repository. `repo.path` is the operator's checkout, not the workspace. |
| `{{workspace}}` | The absolute path the agent works in. |
| `{{branch}}`, `{{base_branch}}` | The run branch and the branch it was forked from. |
| `{{base_commit}}` | The commit the run branch forked from its base at: the newest commit of the local base or `origin`'s that the branch holds, so a stale local base adds nothing to `git diff {{base_commit}}...HEAD`. The base's name when no fork is known. Diff and log against it; target pull requests at `{{base_branch}}`. |
| `{{ship.mode}}` | `pr` or `local`. |
| `{{ship.auto_merge}}` | `true` when the item's `merge` knob is `auto`, else `false`. Only the operator can allow `merge = auto` ([Autonomy levels](guide.md#autonomy-levels)). |
| `{{stage.id}}`, `{{attempt}}` | The current stage and its attempt number (1-based). |
| `{{fan.index}}`, `{{fan.count}}` | This agent's slot (**1-based**, so "reviewer 2 of 3") and the stage's `fan_out`. |
| `{{team.role}}`, `{{team.roles}}` | Team stages only: this agent's role and every role, comma-separated. |
| `{{team.branches}}` | Team stages only: every role's branch for this attempt, comma-separated. In a team stage, `{{workspace}}` is the role's own worktree. |
| `{{run.id}}`, `{{item.id}}` | Archon ids. |
| `{{feedback}}` | The failing agents' summaries and findings from the gate that looped back to this stage, or the operator's feedback when a revision re-runs it. Empty on the first attempt. |
| `{{previous.<stage-id>.summary}}` | The latest summary of an **earlier** stage. Fan-out summaries are joined and labelled `[#1]`, `[#2]`; a team's are labelled `[role api]`. |

An unknown placeholder, a `previous.*` reference to the same or a later
stage, and an unterminated `{{` are all load-time errors.

Every stage also gets a **hand-off**: Archon appends
`## Handoff from earlier stages` to the rendered prompt, with what each
earlier stage reported and, on a later attempt, what this stage's own last
attempt reported. It is a digest of at most 1,200 characters per stage and
4,000 in all, nearest stages first when that runs out. A stage your prompt
already shows through `{{previous.<id>.summary}}` is not repeated there.
A team stage with `roles_from` gets none: its workers see their own task
and the item's request, never another task, so the plan's and their peers'
reports stay out, and so does a
proposal's direction, which the planner carries into the tasks. Workers
that are sent back see the integrator's retry feedback. A failure without
structured slots supplies feedback through the legacy `REDISPATCH:` header.
So a prompt needs `{{previous.*}}` only where the full summary matters;
the next stage is not left to rediscover what changed, where, how it was
verified and what is still open. That is what a stage summary should say.

### The stage contract

Archon adds a **stage contract** to every agent as its instructions, so
pipeline authors cannot forget it. The contract depends on the stage kind:

- **Every stage.** Work only in the workspace, and never ask the operator
  anything. Finish with Aether's `complete_task` and a concise summary. Fail
  with `fail_task`, starting the error with `BLOCKED:` when a human must act
  and with `ESCALATE:` when the task does not fit the pipeline.
- **Review and test stages, and any gated stage.** The result carries
  `structured` data `{"verdict": "pass"|"fail", "findings": [{"severity",
  "blocking", "title", "detail", "path"}]}`, and the summary ends with `VERDICT: PASS` or
  `VERDICT: FAIL`. Each finding is marked `"blocking": true` when the stage
  prompt's rule makes it fail the verdict, else `false`; an unmarked finding
  blocks when its severity is `blocking`, `blocker`, `critical` or `high`.
  A standalone `kind = "review"` stage gives each blocking finding a
  verbatim `citation` and a rerunnable `probe` with `command`, `expected`,
  and `observed`. Submission and settlement both enforce the evidence rule
  in the issued contract. Earlier contracts allow a citation or evidence.
  Archon stores why a verdict reads as unknown beside it (`verdict_note`:
  `disputed_pass`, `missing_verdict_line` or `hedged_verdict`). Before it
  finishes, the agent calls `submit_verdict` with the result it is about to
  finish with (see "Restating a verdict" below). Archon reads a structured `verdict` key first, whatever
  it holds, then a structured `result` or `status` that opens with a
  verdict word or a `VERDICT:` label (decisive even when unreadable), then
  the summary's last `VERDICT:` line that starts at column 0 outside block quotes and fences (an indented
  line belongs to a list item or code, and a line right after a quote
  line, its `>` indented under four columns, lazily continues the quote's
  paragraph as in CommonMark until a blank line or a block that interrupts
  a paragraph: a heading, a thematic break, a bullet or `1.` item, a fence).
  Letter case and markdown emphasis
  (`**Verdict:** PASS`) do not matter, and `_`, `-` and spaces between words
  are alike. Contracts ask for `pass` or `fail`; `pass`, `passed`,
  `approve`, `approved`, `lgtm`, `accept`, `accepted` and `ok` read as pass,
  and `fail`, `failed`, `fails`, `reject`, `rejected`, `changes requested`,
  `request changes`, `needs changes`, `needs work`, `blocking` and `block`
  read as fail. Anything else counts as fail, and so
  does a choice or a hedge: any word after the verdict word, in
  parentheses too, before the first `—`, `:`, `;`, `.`, `!`, ` - ` or line
  break (`PASS or FAIL`, `PASS, but two failed`, `PASS (pending fixes)`). A
  fail may be explained after one (`FAIL — two findings`), and so may a
  pass (`Verdict: pass. No blocking findings; the fix is covered.`), on its
  line and the summary's lines after it, unless the explanation takes it
  back: a fail word, a second `verdict`, a negation or a condition (`not`,
  `don't`, `never`, `until`, `unless`, `if`, `pending`, `but`, `however`,
  `except`, `before`, `after`, `first`, `only`, `yet`, `must`,
  `required`, `requested`, `needs`, `missing`, `unsafe`, `outstanding`), a
  blocker, regression or `critical` nothing denies (`one blocker remains`,
  not `no blocking findings` or `non-blocking`), or a `no` before anything
  but findings, issues, blockers, regressions, critical ones, bugs,
  problems, concerns, defects or objections (`PASS — no tests`). Such a
  pass counts as fail.
  This errs on the safe side: `PASS — 0 failed` is refused too, so put
  details above the verdict line and end the summary with it.
  A structured pass counts only when the summary's last `VERDICT:` line
  and its JSON (the whole summary, its one fenced block, or else an object
  opening it on lines of its own) `verdict`,
  `result` or `status`, where it has them, pass too. No pass, wherever it
  is stated, counts beside a finding marked `"blocking": true`, or one
  with no mark of `blocking`, `blocker`, `critical` or `high` severity, in
  `structured` or the summary's JSON. A summary
  written as `{summary, structured}` has its inner summary read the same
  way. The gate's refusal quotes what the agent wrote.
  Known limitation: of CommonMark, the parser models only block quotes,
  list indentation and fences, and reads other constructs as plain lines;
  a verdict it cannot settle counts as fail, never as pass, so write a
  plain `VERDICT:` line at column 0.
- **Restating a verdict.** A finished agent cannot be asked again, so every
  contract with a Verdict section tells its agent to call `submit_verdict`
  with the `summary` and `structured` (an object) it is about to finish
  with. Archon reads them as the gate will. It accepts a fail or a pass
  whose required records hold. A verdict that reads as neither (a pass
  beside a blocking finding, no verdict, a hedged one) is answered with what to
  change, and the agent submits the corrected result with `"restating":
  true`: that submission is final, whatever it reads as. An unreadable
  submission repeated without the mark restates nothing and is given the
  same ask again, so an answer lost on its way costs nothing; a submission
  that reads as a pass or a fail after the ask is the restatement, marked
  or not. The ask and the final answer are kept per stage attempt: neither
  a restarted archond nor a replacement of the attempt's stage run (its
  agent woken at a deadline, a fresh agent after an infrastructure failure)
  gets a second one, and a later attempt has its own. A final restatement
  that is a fail, or still unreadable, is the stage's verdict even if the
  agent then finishes with a pass, and its findings, not the result's, say
  whether it names the environment. The failure report, and the feedback a
  loop passes on, then show what that restatement said (its summary and
  findings, up to 8,000 characters) ahead of the result the agent finished
  with. A pass is only ever read from the
  finished result itself, so the tool cannot pass what the gate would not.
  Only the agent of the attempt's current stage run is answered: one whose
  stage run a replacement superseded is refused, and one that calls before
  Archon recorded its spawn or wake waits a few seconds for the record.
  A stage whose agent never calls the tool, or was asked and never
  answered, is read from its result as before. Every stage run of the
  attempt that ends keeps the ask and the restated reading as
  `restatement`.
- **A review-only run's lead** (the stage holding the review of a pipeline
  that delivers nothing, such as `review`). The review is the run's whole
  outcome, so its verdict is recorded with `complete_task`, a fail included,
  in the same `structured` `verdict` and `findings` beside the review record;
  `fail_task` means only that the review could not be done. The lead fixes
  and commits nothing: blocking findings make its verdict `fail`, and the
  item's error lists them. A result stating no verdict of its own (metadata
  such as `"status": "done"` states none) is read by its review record's. The
  run fails on any verdict but pass, which never merges.
- **The stage `[pipeline.ship]` names.** `## Ship record`: commit with the
  repository's git identity, leave a clean tree, do not push, and return
  `commit`, `tree`, `checks` and `pr` in `structured` (see "Shipping").
- **Stages that owe a review or ship record** submit their proposed result
  through `submit_verdict` before finishing. A refusal names the field and
  what a valid value looks like; correct it and submit again. Settlement
  rechecks the records against the branch and Aether.
  A *malformed* record, one that rewriting alone can answer (no `structured`,
  a missing or invalid `commit`, `tree`, `pr.title` or `pr.body`, a review
  with no readable verdict, an allowed skip without its `reason`, a `commit`
  or `tree` naming another than the head whose review holds (or, on a refresh
  owing no reviewer, than the checked head), or a pass whose reviewer list is
  wrong while the agent has completed `reviewer` children enough to name: too
  few or too many, or one named twice), gets two corrections at the same branch
  head. A third such refusal there is final:
  later submissions are refused and the stage fails with that refusal. A new
  commit starts over and needs its review as ever; a head the branch returns
  to keeps its count. What needs more than a rewrite is not counted, such as a
  reviewer that did not pass the head or still runs, too few reviewers to
  name, a skip where review is required, or a result Aether cannot show. At
  one head, a correction never turns a refused record's `fail` into a pass, or
  its pass into `skipped`, and no `no_change` record follows a refused `fail`
  there. Only `submit_verdict` offers corrections: an agent that completes
  without it is settled as described under review records. The cap binds
  `submit_verdict` and a completion handing in a record: a reply with no
  `structured`, a stated failure or `fail_task` is settled as before.
- **Ship stages**, in a pipeline of your own that has one. `structured`
  includes `{"pr_url": …}` or `{"commit": …}`. The commits a ship stage is
  given are delivered as they are: it does not amend, rebase, squash or
  reset them. It may reword a commit message that breaks a repository rule,
  and then shows that `git rev-parse HEAD^{tree}` did not change.
- **Propose stages.** Read, but change nothing. The proposal goes to
  `<workspace>/.archon/reports/proposal/index.html`, `structured.reports`
  lists it, and the summary states the approach on its own, because the
  operator may approve it from the summary.
- **Report stages.** HTML goes under
  `<workspace>/.archon/reports/<name>/index.html`, and
  `structured.reports` lists the files for Archon to publish (in Lavish, when
  it is installed).
- **Team stages.** The agent is told its role and the other roles, to
  change only its own worktree and never a peer's, to stay within its
  role, and to commit on its branch without pushing. It is told a roster
  will arrive (a later version supersedes an earlier one), and to use
  `send_message` with a peer's agent id to agree interfaces early, to
  report a breaking change, and to ask for help debugging, in concise
  messages. It must never block on a peer for long: it proceeds on its
  best assumption and states that assumption in its summary. A role's
  `role_prompts` entry is appended to its prompt under `## Your role`.
- **Read-only workspaces** and **fan-out stages** get an explicit "do not
  modify files" rule.
- **An agent that can delegate** gets the `## Delegation` section (see
  "Delegation"), and **the stage a declared review names** gets
  `## Review on record` (see "A declared review").
- **Every agent of a worktree item queued after others** (`depends_on`)
  gets a `## Dependencies` section with each dependency's branch and PR.
  An unmerged dependency in the same repository that delivered a branch of
  its own becomes the real `{{base_branch}}`: Archon forks from the first
  parent's branch, merges other parents, and targets the parent branch when
  opening the PR. One that shipped nothing, or shipped `onto` another pull
  request, is only waited for: the branch forks from the base.
  Review and diff against this base. Dependencies in other repositories
  give context without contributing a Git branch.
- **Initiative members** get the shared contract (2 KiB at most by default,
  `[limits] initiative_contract_bytes`) and every
  sibling's repository, branch, PR and state. For `atomic=true`, the ship
  stage keeps its PR a draft and does not enable auto-merge. The daemon
  links sibling PRs and marks them ready after every member passes.

Your prompt therefore says *what* to do. It does not need to repeat how to
finish.

### Writing a good stage prompt

- **Give a role, the inputs and the goal in the first paragraph.** Say who
  the agent is, what it receives, and what "done" means.
- **Include `{{task.brief}}`.** Stage agents see nothing of the conversation
  that led to the item.
- **Wire the stages together.** Hand earlier results forward with
  `{{previous.<id>.summary}}`, and tell each stage what its summary must
  contain for the stages after it.
- **Show `{{feedback}}` in every `goto` target and in the first `work`
  stage**, and tell the agent to deal with every finding. The first work
  stage is where a change-report revision sends the operator's feedback.
  Without the placeholder, Archon appends the feedback at the end of the
  prompt, where the agent may give it less weight.
- **For gated stages, state the verdict rule precisely.** For example: "fail
  if any critical or high finding". A vague rule makes the gate flaky.
- **For fan-out stages, give each slot a lens with `{{fan.index}}`.** For
  example, reviewer 1 checks correctness, reviewer 2 security and reviewer 3
  design. Parallel agents then find different problems instead of the same
  one three times.
- **Never name a model.** Model and effort are chosen per item by the
  orchestrator within the operator's allowlist. Put advice in `[nudges]` and
  stage `nudge` fields instead ("prefer the strong tier", "the fast tier is
  enough"), and the orchestrator weighs it against the allowlist.

## Stages the autonomy knobs add

Two of an item's autonomy knobs need stages that most pipelines do not
declare (ARCHITECTURE §18). Archon inserts them into the run's copy of the
pipeline:

| Knob | Inserted stage | Where |
| --- | --- | --- |
| `proposal = lavish` | `propose`, kind `propose`, prompt `pipelines/_shared/propose.md` | First. The run then waits for the operator to approve the direction. |
| `proposal = live` | `design`, kind `design`, prompt `pipelines/_shared/design-live.md` | First, instead of `propose`. A long-lived agent (`keep`) with a 240-minute timeout runs the app while the operator comments on it; the run then waits for the operator to approve the ledger. See [design-sessions.md](design-sessions.md). |
| `report = with-pr` or `before-pr` | `report`, kind `report`, prompt `pipelines/_shared/report.md` | Last, right before the change ships (before the `ship` stage of a pipeline that has one). With `before-pr` the run waits for the operator before shipping. |

All three values apply only to pipelines that ship, through `[pipeline.ship]` or
a `ship` stage. An inserted stage has
`fan_out = 1`, no gate, `allow_delegation = false` and a 45-minute timeout for proposal or report.
Live design has a 240-minute timeout. If the item's
`model_plan` does not name it, it gets the first choice of the pipeline's
first stage.

**Declaring your own.** A pipeline that declares a `propose` stage, or a
`report` stage before the change ships, gets no duplicate. The knobs gate
your stage instead, and when several report stages come before shipping,
the last one is the change report. Your propose stage must be first, and it
should write the page and summary its stage contract asks for. Without
`proposal = lavish`, a declared propose stage still runs, but nothing waits
for the operator. The stage ids `propose` and `report`, and the prompt file
names `archon-propose.md` and `archon-report.md`, are reserved for the
inserted stages. A pipeline that uses them for something else is refused
when a knob needs the stage.

**The live design stage.** `proposal = live` inserts `design` (kind `design`)
instead of `propose`. It has no fan-out and no gate of its own; the proposal
gate applies to it exactly as to `propose`, with the same Approve, Revise and
Reject. The agent is kept so it waits for notes between requests, and the stage
needs `workspace = "worktree"` because it edits and commits code. Its contract
tells it to run the dev server from the worktree under `setsid`, record its
actual PID under `.archon/services/`, call `design_preview`, make one
commit per note with an `Archon-Note: D<n>` trailer, and on `finish` stop the
server and complete. Archon builds the approved intent from its own records
rather than the stage's `structured` output. The stage id `design` and the
prompt file `archon-design.md` are reserved; a pipeline that declares its
own first `design` stage gets no duplicate. At most one `propose` or `design`
stage is allowed, and it must be first. Choosing live design for a pipeline
with a custom written `propose` stage requires changing that stage to
`design` or removing it.

Later stages get extra context in their prompts:
- Every stage after `propose` gets the proposal's summary, whether the
  operator approved it, and the operator's note.
- The inserted report stage gets every earlier stage's summary.
- The change report's summary goes into the pull request body under
  `## Change report`: archond puts it there, and a `ship` stage of your own
  gets it in its prompt.

**Proposal and change-report pages.** The shared prompts scale page detail to
the task. Both pages always state the goal, approach or decision, risk,
acceptance check, and open operator decisions (including when there are none).
For a trivial task, those points should fit in a few lines. Alternatives,
file-by-file detail, design rationale, diagrams, verification evidence and
follow-ups are added when they help explain the work, material risk, or open
findings. Page paths, gate behavior and report metadata do not change.

## Worked example: `bugfix-tdd`

This tutorial splits a bug fix into reproduce → fix → review stages, with
two reviewers to demonstrate fan-out. For an ordinary bug, `direct` is
enough: its one agent reproduces, fixes and checks it. Raise its review
level for security or concurrency bugs.

[`docs/examples/pipelines/bugfix-tdd/pipeline.toml`](examples/pipelines/bugfix-tdd/pipeline.toml):

```toml
[pipeline]
name = "bugfix-tdd"
description = "Reproduce a bug with a failing test, fix it, two independent reviews, then ship"
version = 1
workspace = "worktree"
requires_repo = true

[pipeline.ship]
stage = "fix"

[nudges]
tier = "balanced"
independent_reviewers = true
notes = "For bug reports with a clear symptom. A failing test is committed before any fix."

[[stage]]
id = "reproduce"
kind = "work"
prompt = "reproduce.md"
nudge = "A careful model at medium effort; it only writes a test."

[[stage]]
id = "fix"
kind = "work"
prompt = "fix.md"
nudge = "A strong coding model at high effort."

[[stage]]
id = "review"
kind = "review"
prompt = "review.md"
fan_out = 2
gate = "all_pass"
nudge = "Two reviewers on different models when the allowlist permits."
on_fail = { goto = "fix", max_loops = 2 }
```

What happens for one item:

1. `reproduce` (attempt 1) commits a failing test. Its summary names the test
   and the failure.
2. `fix` (attempt 1) sees that summary through
   `{{previous.reproduce.summary}}`, fixes the root cause, commits, and
   returns the ship record for that commit.
3. `review` starts two agents. They may run on different models, because
   the orchestrator follows `independent_reviewers`. Both must pass.
4. If a reviewer fails the change, `fix` runs again (attempt 2), and
   `{{feedback}}` holds that reviewer's summary and findings. Then `review`
   runs again (attempt 2). After two fix loops, a third failing review fails
   the run.
5. Once both reviewers pass, archond checks that the worktree still holds
   the tree the last `fix` recorded, then pushes and opens the PR, or
   leaves the commits on the run branch, depending on the repository's
   ship mode.

A `model_plan` for `enqueue` is optional. It names the stages whose model
the orchestrator wants to choose, and each fan-out stage may list one
choice per agent:

```json
{"fix":    [{"tier": "strong", "effort": "medium"}],
 "review": [{"tier": "fast", "effort": "low"},
            {"tier": "fast", "provider": "codex", "effort": "low"}]}
```

A choice names an exact `model` (`provider/model`, as `list_models` gives
it) or a `tier`, optionally with a `provider`. Archon resolves a tier from
Aether's catalog within the model policy, on the orchestrator's provider
unless the choice names one, and falls back to a lower tier where the
provider has none. `get_item` shows the tier and the model it resolved to.
With `[models] provider_weights` set, the item's routed provider takes the
orchestrator's place, as long as its best model reaches the stage's floor:
the tier asked for, or the stage's `min_tier` when that is lower. A choice no
weighted provider can serve at that floor is refused. Weights are scaled by
each provider's quota headroom: the item waits while every provider meeting a
stage's floor is out, and moves its unstarted stages when its own runs out.

A choice that leaves out `effort` gets the stage's default `effort` (`medium`
unless the stage sets one). An effort above it needs a `model_reasons` entry
for that stage, or the request is refused with the stage and its default; a
lower effort needs none. A stronger tier at lower effort often beats a weaker
one at max effort: effort buys deliberation, not capability. Raise it on a
weaker tier only for long, well-specified, test-verifiable work.

A stage the plan leaves out, here `reproduce`, gets Archon's default: the
choice learned for that pipeline and stage where there is one, else a model
of the pipeline's `[nudges] tier` (never above `[models] max_default_tier`,
`strong` by default), else the orchestrator's own model when the model
policy allows it, at the effort the tier suggests: `fast` low, `balanced`
medium, `strong` high, never above the policy's `max_effort`. Archon refuses a plan that names a stage the pipeline does
not have, lists more choices than a stage has agents, or picks a model the
policy does not allow.

Learned routing honors the stage's `min_tier` and `min_effort` when set.
Archon applies the configured tier and effort caps first. The stage's
ordinary `tier` and `effort` defaults are advisory for learning. An explicit
plan still takes precedence, and the usual defaults fill any stage without
an eligible learned route. `archon lessons why` shows the selected learned
model and effort, the evidence behind it, and whether its cost is unknown.

## Overriding a built-in

To change a built-in pipeline, for example to give `refactor` two
reviewers:

```sh
cp -r pipelines/refactor ~/.config/archon/pipelines/
$EDITOR ~/.config/archon/pipelines/refactor/pipeline.toml   # review: fan_out = 2
archon pipelines check
```

Your copy now replaces the built-in everywhere. Delete the directory to go
back to the built-in.

## Built-in pipelines

| Name | Stages | Nudges |
| --- | --- | --- |
| `direct` | implement | balanced tier; review level `none` unless the item asks. The pipeline an item runs when it names none. One agent implements, runs the affected tests, commits and returns the ship record. The cheapest path for a change one author can make and check, whatever its size; the agent escalates risky work. |
| `adaptive` | build (work, delegation enabled, holds the review) | balanced tier; review level `standard` unless the item asks. One lead that builds alone or delegates independent parts, has it reviewed by as many independent reviewers as the item's review level asks for, and Archon ships it. |
| `refactor` | baseline/characterize → refactor → verify (`all_pass`, back to refactor ×3) → review (1, `all_pass`, back to refactor ×2) | balanced tier, independent reviewer. Structure-only changes; use `direct` for behaviour changes. |
| `performance` | measure → optimize → verify (`all_pass`, back to optimize ×3) → review (1, `all_pass`, back to optimize ×2) | strong tier, independent reviewer. For a specific slow path with a measurable goal, not speculative micro-optimization; use `direct` for ordinary changes. |
| `agent-testing` | plan → exercise (2 exploratory testers) → report (HTML) | balanced tier, independent testers |
| `code-audit` | scope → audit (3 lenses, report) → report (HTML with issue drafts) | strong tier, independent auditors. Read-and-report only; findings become follow-up items. Use `ask` for a single question or `agent-testing` to exercise the product. |
| `e2e-testing` | setup → e2e (`all_pass`, back to setup ×1 for an environment finding) → report (HTML with screenshots) | balanced tier. Lenient: product defects land in the report, not the gate. |
| `e2e-strict` | setup → e2e (`all_pass`, strict scenarios, back to setup ×1 for an environment finding) → report (HTML with screenshots) | balanced tier. Any failed, skipped or missing scenario fails the run. For release validation. |
| `release-journey` | setup → journeys (`all_pass`, strict scenarios, back to setup ×1 for an environment finding) → report (HTML with screenshots) | balanced tier. Runs the repository's [product journeys](journeys.md) in the shipped artifact with real engines; any journey that does not pass fails the run. |
| `review` | review (work, delegation enabled, holds the review) | balanced tier; review level `standard` unless the item asks. Queued `onto` someone else's pull request, a fork's included; changes and pushes nothing. A pass of the frozen head is what lets `archon merge` merge that pull request (see the [guide](guide.md#reviewing-a-contributors-pull-request)). |
| `ask` | answer | balanced tier. Read-only, and no repository required. With one, it works in a disposable snapshot of the repository's `HEAD` commit, so it sees committed work only. |
| `errand` | errand (report) | balanced tier. A small job answered in text or as a Lavish page, with no repository changes or outward side effects. Scratch workspace, repository optional. Use `ask` for repository questions in text, and a shipping pipeline for changes. |
| `design-doc` | research → critique (`all_pass`, back to research ×2) → report (HTML design/RFC) | strong tier, independent critic. Before a large or ambiguous change; no product-code changes or shipping. Use `proposal: lavish` for design and implementation in one item. |

The first four change a repository, and archond ships each of them once
its last stage has passed (see "Shipping"); none has a ship agent. Their
prompts, in [`pipelines/`](../pipelines/), are a good starting point for
your own. Each pipeline directory stays self-contained.

### `direct`

Use `direct` for any change one author can make and check, whatever its
size: a fix, a feature in familiar code, tests, docs, a dependency upgrade,
a mechanical sweep. An item that names no pipeline runs it. One agent does
all of it. It
implements the change, runs the tests the change affects, commits, and
returns the ship record; archond ships. There is no other stage, and the
stage contract and prompt are the shortest of any pipeline that ships.

Review is the item's choice. `direct` declares
`[pipeline.review] level = "none"`, so an item that says nothing runs with
no reviewer and the agent is a leaf that cannot delegate. An item enqueued
with `review = standard` or `strict` makes the agent delegate one or three
independent reviewers of its committed change, and Archon verifies them
(see "A declared review"). Under an operator ceiling of `standard` or
`strict`, every `direct` item is reviewed at least at that level.

The agent escalates before committing if the change's potential impact
calls for a lead who can coordinate fixes and verification, or if the
change reaches beyond the request's scope.

### `adaptive`

Use `adaptive` for a repository change where one lead that keeps its
context through the whole change and its fixes saves restarts. A
change one author can make and check is cheaper in `direct`, with the
review level its risk calls for. It is one build pipeline: the lead decides
whether to build alone or split, implements, verifies and fixes the change,
and has it reviewed:

- **Split by how the work fits.** Independent work can run in parallel when
  the lead can define ownership, interfaces and end-to-end acceptance. One
  lead builds when shared context, integration or validation dominates. The
  lead checks available capacity and capabilities and weighs time saved
  against briefing and integration. The operational limit is 2 to 8 parts,
  each with its own paths and interface contract. The lead passes on
  cross-cutting requirements and sequences dependent parts after their
  prerequisites. Archon sends each builder the request verbatim.
- **Builders are bounded.** The pipeline declares `[pipeline.workers]`:
  balanced tier, medium effort, at most 4 at once. An item's `build.workers`
  plan key replaces that (see the model plan above). The lead's contract states its
  own model and tier beside the worker models allowed, and offers to let its
  builders message each other (see "Peer messaging"); the lead's result
  records `builders` as `{"started", "roster", "peer_messages"}`.
  `[limits] peer_messaging = false` in the global config drops the offer, so
  talk on and off can be compared with one pipeline.
- **Commits first.** The lead commits the settled change under the
  repository's commit rules (Conventional Commits with a lowercase
  imperative subject where the repository states none), with the configured
  Git identity and no model or tool attribution. Archon delivers those
  commits as they are.
- **Review, beside the checks.** It delegates the reviewers the item's
  review level asks for (none, one, or three working alone) on the
  committed change: each a fresh read-only child, preferably on a different
  allowed model. It runs the full build, lint and test suite once while
  they read. A reviewer is handed the acceptance criteria, the exact base
  and head commits, the changed paths, the checks with their results and
  the known risks. The lead sizes the review by what the change could break
  and how serious or reversible the impact would be, within the floor and
  cap in its issued contract. See the [reviewer effort policy](configuration.md).
- **Fixes.** Blocking findings are fixed in new commits and the affected
  checks rerun; the full suite runs again only for a fix with broad impact
  or where the project's policy demands it. A second look, by new children
  at the new head, is owed after a failed verdict, and after a pass only
  when a later commit changes production behaviour, security or an
  invariant, or adds scope: one new child reads only the fix, given the
  open findings, whatever the level; only the first whole-change read takes
  three where the level asks for three. Follow-ups (non-blocking findings)
  are listed in the `pr.body` and left.
- **Review orders.** On the initial read, review the whole change against the
  original request and its specs and report every finding in one verdict.
  Each blocker needs a verbatim requirement `citation` and a rerunnable
  `probe` with `command`, `expected`, and `observed`. For a defect provable by
  inspection, `evidence` containing the code `path`, positive `line`, and
  verbatim `quote` can replace the probe. Unsupported claims are follow-ups.
  On a fix review, use the full original request for reference and the list
  of open IDs and required fixes as the mandate. Read the delta from the
  last reviewed head. Return confirmed IDs in `resolved_findings` and keep
  the ID on each finding still open.
- **New findings on a fix review.** Give each would-be blocker its own
  `failure_scenario` and `classification`. A `regression` cites changed
  lines in `delta_lines`. A `serious-security-or-data-loss` finding explains
  the impact and can block at any age. For `pre-existing`, show the same
  failure at the same location in `paired_heads`. Give the path and the
  full commit, line number and matching code for the first failed head
  (first reviewed head if none failed) and the delivered head. Include the
  delta base when it differs from the first head. Only a proven pre-existing,
  non-serious issue becomes a follow-up. An inconclusive comparison keeps
  the blocker, even without a probe. A newly requested test alone is a
  follow-up. The gate judges each finding in a mixed list and fails the
  round if a blocker remains. Put the explanation in the structured record
  and use a bare verdict in the summary. A positive blocker count, an open
  blocker, or ambiguous prose anywhere in the report holds a pass. A note
  about a completed fix needs confirmation in `resolved_findings`.
- **Already-issued contracts.** A lead issued its contract before the two
  orders keeps its original reviewer instructions and evidence rules on
  both reads. Under the probe rule a new blocker missing a citation or a
  complete probe becomes a follow-up. Under the earlier rule a blocker
  needs a citation or evidence, and a finding missing both is refused.
  The lead rereads the cited text before fixing; a finding the request or spec
  refutes it disputes, quoting that text, instead of changing code, and the
  next reviewer upholds it with a citation or withdraws it with
  `"status": "withdrawn"` in `resolved_findings`. Delta reviewers get the
  request verbatim and each cited text, and check that no fix changed other
  requested or documented behaviour. A reviewer whose tools cannot run returns
  `"verdict": "unable"` with a `reason`: no verdict and no round, as is a
  reviewer whose task failed. Its lead replaces it once, on another reviewer
  model its contract names. If that fails too, or more than eight
  reviewers of the attempt could not run, Archon records exhaustion,
  cancels further reviewer dispatches, and settles the stage as
  `REVIEWER INFRASTRUCTURE:`. At three failed rounds, finish committing fixes for every
  open blocker with `Review-Fix: <id>` trailers and wait for Archon to request
  one final confirmation; Archon sends it, or ends the stage after 30 minutes
  with no new commit and nothing the lead delegated running. While trailers are
  missing it names the IDs and the head they must follow, and says so again when
  either changes. Large finding lists are linked from the handoff.
  For a dispute, a distinct empty commit can carry the trailer and quote
  the text that refutes the finding. The confirmation must explicitly
  withdraw every finding addressed only by such a commit. An unchanged
  tree provides no evidence of a code fix.
  Missing fixes, a failed confirmation, or early completion escalates. A
  retry on the same branch keeps the earlier runs' reviews while the branch
  holds their heads, so its new lead owes only the whole reads they lack and
  a delta review of its own commits; a
  fresh retry or a rewritten history owes the whole review again.

That review is the pipeline's: `adaptive` declares
`[pipeline.review] level = "standard"` on `build` (see "A declared
review"), so Archon fails an item whose `build` put fewer verified
reviewers on record than its review level asks for. The lead ends with the
ship record, and archond ships it (see "Shipping"): an uncommitted change
refuses the delivery, and so does a head tree other than the one the lead
recorded. Both ship modes work.

Select it with `pipeline = "adaptive"` or as a repository's
`default_pipeline`. The `review` knob alone never selects it: without a
named pipeline, an item runs `direct` at the level it asks. With
`adaptive` named, `review` sets how much review the lead owes: leave it out
for one reviewer, say `strict` for three, or `none` for a change that needs
no second reader, where the operator's ceiling allows it. Proposal and
report knobs work normally: `proposal = lavish` inserts `propose` before
`build`, `report = with-pr` inserts `report` after it, and `report =
before-pr` also requires operator approval before archond ships. A
requested report revision returns to `build`.

### Team stages and swarm plans

`swarm` was a built-in until this release and is retired: `adaptive`'s lead
now can delegate independent parts. Enqueueing `swarm` with no user or
repository pipeline of that name is refused with: "swarm" was a built-in that
Archon removed; use adaptive, whose lead can delegate independent parts,
or docs/examples/pipelines/swarm as a user pipeline. An item queued on `swarm`
before the upgrade fails at start with that reason and blocks nothing else.

Its files live on as an example user pipeline,
[`docs/examples/pipelines/swarm/`](examples/pipelines/swarm/), which shows the
team-stage machinery that stays available to user pipelines: a team stage
with `roles_from`, a plan file and roster messages. Copy it into
`~/.config/archon/pipelines/` or a repository's `.archon/pipelines/` to use
it. It suits only a large request that splits into three or more independent
parts (such as a frontend, a backend and the API between them) built at the
same time, each in files no other part touches. A strong planner settles the
design and writes precise tasks; cheap workers build them in parallel; a
strong lead integrates, has the change reviewed and hands it in for shipping.
The example's stages:

1. `plan` (work, tier `strong`) researches the change and writes a plan
   to `.archon/swarm-plan.json` in the run worktree and leaves it
   uncommitted (see "Swarm plans" below). When it passes, archond reads the
   file, hides it from git through `info/exclude`, refuses a plan the
   planner committed, checks it and gives
   `build` one role per task. A plan it refuses fails the stage with
   every problem listed. A change that does not split is escalated
   instead, recommending `adaptive` or `direct`.
2. `build` (team, `roles_from = "plan"`, tier `fast`) runs one worker per
   task, each in its own worktree and branch forked from the run branch. A worker's prompt holds its own task, the paths it owns, the
   interfaces it provides and consumes, every interface of the plan and
   its acceptance commands, never another task's objective. Just before
   that role section comes the item's whole request, marked as reference:
   the worker builds only its task and follows a rule of the request that
   touches its part.
   Archon sends each worker the team roster so that peers can settle an
   interface question with Aether's `send_message`, and a worker that sees
   a requirement of the request a peer's part must meet tells that peer
   once, without waiting; an Aether without messaging leaves workers to
   work alone from the plan. Archon merges
   the workers' branches in plan order.
3. `integrate` (work, tier `strong`) runs every task's acceptance
   commands, the plan's checks and the repository's fast checks on the
   merged change. A task whose own part is wrong goes back to its worker:
   the integrator calls `complete_task` with a fail verdict and
   `redo_slots` in its structured result. The list contains distinct
   zero-based indexes in the plan's `tasks` array. The summary says what
   to fix. `on_fail` returns to `build`, which runs and merges only those
   slots and carries forward the other workers' results. Stage output
   for the new attempt includes carried results with their original
   attempt numbers. Omitting the list runs the whole team again.
   This happens at most twice. On the third attempt the integrator
   fixes what remains itself or fails. It never commits the plan file, delegates the reviewers the item's review level asks for
   (`[pipeline.review] level = "standard"` on `integrate`), and returns
   the ship record; archond ships it.

The `model_plan` stage ids are `plan`, `build` and `integrate`. A stage
the plan leaves out gets its `tier`, falling back to the best model the
policy permits below it; `build` may list up to 8 choices, one per worker
in task order. Owned paths are kept by instruction and checked by the
integrator: an Aether workspace does not narrow what a worker may write.

#### Try it

Once the example is installed as a user pipeline named `swarm`, name it from
the command line and, to vary engines, give a
model plan (a `build` list of up to 8 choices is taken one per worker in
task order, so a `codex` worker can sit beside Aether ones):

```sh
archon queue add --title 'Add the export command' --pipeline swarm \
  --brief-file brief.md --model-plan-file plan.json
```

```json
{"plan": [{"tier": "strong"}],
 "build": [{"tier": "fast"}, {"tier": "fast", "provider": "codex"}],
 "integrate": [{"tier": "strong"}]}
```

In chat, the orchestrator routes `direct` for one author and `adaptive`
for one lead that decides whether to split; it names a user `swarm` pipeline
only when you ask for it. Watch the run with `archon queue show <id>`:
`plan` first, then one `build` worker per task, then `integrate`.

#### Swarm plans

The plan is JSON, at most 64 KiB:

```json
{
  "version": 1,
  "summary": "What the change does and how the tasks fit together.",
  "checks": ["cargo check --workspace"],
  "tasks": [
    {
      "id": "parser",
      "objective": "What to build, precisely: behaviour, edge cases, tests.",
      "paths": ["crates/parser/src/plan.rs", "crates/parser/tests/plan.rs"],
      "provides": [{"name": "parse_plan", "signature": "pub fn parse_plan(text: &str) -> Result<Plan, PlanError>"}],
      "consumes": [],
      "acceptance": ["cargo test -p parser plan"],
      "depends_on": []
    }
  ]
}
```

Archon refuses it unless:

- `version` is 1, `summary` is not empty, and no other field is present;
- it has 2 to 8 tasks, and no more than the item's agent caps run at once,
  since a team is admitted whole;
- each task `id` is a role name (1 to 32 of `[a-z0-9-]`, starting and
  ending with a letter or digit, no `--`) and unique;
- each task has an `objective`, 1 to 64 `paths` and 1 to 16 `acceptance`
  commands, and the plan 1 to 16 `checks`; a command is one line;
- each path is relative and normalised, has no glob or backslash, and is
  not inside `.git` or `.archon`; no path of one task equals, contains or
  lies inside a path of another;
- interface names are unique, each with a signature, and every name a
  task `consumes` (at most 32) is provided by another task or is a path
  the run's fork commit already holds, such as an existing module;
- `depends_on` names only earlier tasks, so plan order is merge order.

The roles a plan gives are recorded with the run, like a steer's edit, so
a restart rebuilds the run without reading the file again. Once `build`
has run, a later plan must keep its task ids; it may reword their tasks.

### `errand`

Use `errand` for a small self-contained job that changes no repository:
research, compare, summarize, check, draft or explain. It always answers in
the stage summary. When a visual answer helps, it also writes one
self-contained HTML page at `.archon/reports/errand/index.html` for Archon
to publish in Lavish; a text-only answer returns `"reports": []`.

It runs in scratch, with or without a repository. An attached repository's
operator checkout is read-only by instruction; commands against its code
run only on an independent throwaway copy inside scratch. No outward side
effects are allowed: pushes, PR or issue comments, merges, messages,
purchases and paid API calls stay with the orchestrator. Use `ask` for a
repository question answered in text, and `direct` or another shipping
pipeline for a repository change.

Published pages and their relative assets normally have durable copies outside
scratch, under `<data>/reports/<report-id>/`. If copying fails, Archon publishes
the original with a warning that it disappears when scratch is collected.
Other files it creates (CSVs, scripts, drafts) are temporary scratch files;
the summary lists their paths. `archon gc` deletes scratch directories
after `worktrees.gc_after` (default seven days) following the last finished
run, once the item also passes gc's age checks. `--older-than` overrides
the age cutoff. With `worktrees.auto_gc` on, passes run at startup and
every 30 minutes. See [workspace retention](ARCHITECTURE.md#132-worktree-gc).

### End-to-end modes: `e2e-testing`, `e2e-strict` and `release-journey`

All three set up the product, run user scenarios against it and report with
screenshots. They differ in what fails the run.

| Pipeline | Scenarios come from | A product defect | An environment fault |
| --- | --- | --- | --- |
| `e2e-testing` | the brief, derived by the tester | passes the gate and lands in the report | loops back to setup once, then fails |
| `e2e-strict` | `.archon/e2e/scenarios.json`, which setup writes from the brief | fails the run at once | loops back to setup once, then fails |
| `release-journey` | the repository's `.archon/journeys.toml` ([format](journeys.md#archonjourneystoml)) | fails the run at once | loops back to setup once, then fails |

An environment fault is a verdict that reads as `fail` whose findings
include one with `"fault": "environment"`. Only that sends the run back to
`setup`, which can fix nothing else (`on_fail.when =
"environment_finding"`): a `fail` naming only the product, a timeout or a
crash fails the run at the test stage with one `setup` run spent, and so
does a verdict Archon cannot read (a pass its own findings dispute, a
missing or hedged verdict), whatever its findings name. A tester whose
verdict cannot be read is asked once to restate it, before it finishes,
through `submit_verdict`.

Use `e2e-testing` to explore and report: a run can succeed while its
scenarios fail, so read the report, not the run state. Use `e2e-strict` when
the run decides whether a change is fit to ship, and `release-journey` for
release preparation and changes to user-facing behaviour in a repository
that keeps a journey manifest. In every mode, the test stage's structured
result lists each scenario and its status as `scenarios`, so `get_item` and
`get_stage` show them without the report.

#### Strict scenarios

A `test` stage with `scenarios = "strict"` lists, in its structured result,
the manifest's scenario ids as `expected` and every scenario it ran as
`scenarios`:

```json
{"verdict": "pass",
 "expected": ["login", "checkout"],
 "scenarios": [{"id": "login", "title": "…", "status": "pass", "evidence": "…"},
               {"id": "checkout", "title": "…", "status": "fail", "evidence": "…"}],
 "findings": [{"severity": "high", "blocking": false, "title": "checkout: pay does nothing"}]}
```

The verdict judges only the environment: `fail` means the results cannot be
trusted, and the run loops back as `on_fail` says (in the built-in
pipelines, only with a finding whose `"fault"` is `"environment"`; any
other `fail` fails the run). Given a `pass`, archond
judges the list itself. The gate fails when any scenario's status is not
`pass` (a `fail`, `skipped` or `blocked` one), when an `expected` id is
missing from `scenarios`, and when either list is empty or unreadable: a run
cannot pass by running nothing. That failure is a product defect, which no
loop back can fix, so the run fails at once, whatever `on_fail` says. Its
error names each failed or missing scenario, at most 20 of them. The stage
contract tells the agent the format, and that the stack it tests is private:
temporary homes, private sockets and ports, and config copied without
secrets, never the installed daemons' state or the user's homes.

### The `team-pr` example

[`docs/examples/pipelines/team-pr/`](examples/pipelines/team-pr/) builds one
change as a team and ships it as one pull request; it was a built-in until
1.1.0. Use it when the change spans parts that can be built side by side
with little overlap, such as an API and the UI that calls it. For small or
tightly coupled changes, the split costs more than it saves: use `direct`
or `adaptive`.

1. `plan` (work) writes `.archon/plan.md` and commits it on the run branch:
   the brief split per role, the files each role owns, and the interface
   contract between the roles. The roles fork from that commit.
2. `build` (team, roles `backend` and `frontend`) builds each role's part
   from the plan in its own worktree; Archon merges the branches.
3. `e2e` (test, `all_pass`) sets up and runs the product end to end across
   both parts. Defects go back to `build` as `{{feedback}}`, at most twice.
4. `review` (one reviewer, `all_pass`) reviews the merged change, and
   loops back to `build` the same way, at most twice. Its pass carries the
   ship record: the reviewer names the commit and tree it read, and writes
   the pull request's title and body.
5. archond delivers the run branch as for the other shipping pipelines.

A balanced tier suits `plan`, `e2e` and `review`; give the `build` roles a
strong coding model. The roles are fixed in the pipeline file: copy
`docs/examples/pipelines/team-pr/` to `~/.config/archon/pipelines/team-pr/`,
or to `<repo>/.archon/pipelines/team-pr/` for one repository, and change
`roles`, and optionally `role_prompts`:

```toml
[[stage]]
id = "build"
kind = "team"
prompt = "build.md"
roles = ["api", "web", "mobile"]
role_prompts = { mobile = "Own apps/mobile/ only; call the API as the plan specifies." }
```

`archon pipelines check` in the repository then lists it. Keep
`plan.md` naming your roles, since the plan stage splits the brief for
them. A team of more roles than the caps allow is refused at enqueue.
