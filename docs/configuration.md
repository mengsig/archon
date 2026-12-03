# Configuration

`~/.config/archon/config.toml` on Linux (or `$XDG_CONFIG_HOME/archon/config.toml`),
`~/Library/Application Support/archon/config.toml` on macOS.
`ARCHON_CONFIG_DIR` overrides the directory on either platform; set it
together with `ARCHON_DATA_DIR` and `ARCHON_SOCKET`
([why](guide.md#which-commands-start-archond)). Every field
is optional, and so is the file: `archon setup` writes one with every key
commented out when there is none. Unknown keys are an error, so a typo
cannot silently disable a limit. Only `config.toml` is read. An
`archon.toml` from before 1.0 lying beside it is ignored: `archon doctor`
warns about it, and `archond` says so once in the feed when it starts.

You do not list models or model tiers anywhere. With no `[models]` section
Archon may use every model Aether reports ready (`archon aether models`),
and the orchestrator picks a model and effort for each stage of each item.
`[models]` only narrows that choice. Aether places each model in a tier
(`fast`, `balanced`, `strong` or `frontier`), so a plan may ask for a tier
instead of a model and a new model release needs no Archon change. Defaults
never pick above `max_default_tier`; set it to `"frontier"` to let them.

A `model_plan` (`archon queue add --model-plan-file`, or MCP `enqueue`) maps a
stage id to a list of choices. A choice's `model` must be `provider/model`; a
bare name is refused. A choice may give a `tier` instead of a `model`. For
example, in TOML:

```toml
[[build]]
model = "codex/gpt-6.1-terra"
effort = "high"
```

A tier without a provider runs on the orchestrator's provider, unless
`provider_weights` is set. Then each item is given one provider, picked by
weight from a hash of its id, and all of its tier-only choices run there,
through every stage and retry; `get_item` names it. A provider whose best
allowed model is below a stage's floor (the tier asked for, or the stage's
`min_tier`) is skipped for that stage; with none left, or only ones weighted
0, the choice is refused, naming each provider's best tier. A provider Aether
lists but the table leaves out gets `default_provider_weight`. A repository's
entries and default override the global ones; the rest of the table stays.
An exact `model` or a named `provider` always wins. `archon cost --by provider`
and `model_evidence` show the share each provider got.

With weights set, Archon also reads each provider's usage from Aether (at most
every 30 seconds) and routes by weight × headroom. A window's headroom is what
is left above the reserve per second until it resets, over the even rate
`100 / window length`, clamped to 0..2; a provider's is its tightest window's.
So 30% left resetting in 10 minutes outscores 30% left for five days, and a
nearly spent provider gets almost nothing whatever its weight. `reserve_percent`
holds back part of every window for the orchestrator (on its own provider) and
for the providers named in `interactive_providers`; stages never spend it. A
provider with no report, a stale one, or a reset already passed keeps its plain
weight. An item keeps its provider until that one has no headroom left; its
stages not yet started then move to the best provider that meets their floor,
and `get_item` records the switch. While every provider a stage may use is out,
a queued item waits (`provider_quota`, naming the earliest reset) and a running
one's next stage stays pending (`get_item` says so); each starts once a window
resets, and a stage is never sent below its floor. A kept agent resuming a loop
stays on its provider. `status` and `queue_status`
show each provider's headroom, reserve and next reset. Reserves and interactive
providers are global settings only.

Whatever the weights, `status` and `queue_status` also show each window's pace:
its used percent against its elapsed percent. When a window is projected to run
out before it resets (used ahead of elapsed by more than
`pacing_margin_percent`, default 10, global only), Archon tells the operator and
the orchestrator once per window and throttles nothing. See
[Quota pace](quota-pacing.md).

Unnamed reviewers use the global `[review]` profile. `default_tier` is a
preference, not a floor: Archon picks the best model the effective model policy
(global and repository) permits at or below it, preferring a different provider
from the lead when `prefer_other_provider` is set and a permitted model of
another provider exists. If no permitted model reaches the tier, the contract
names the best permitted one, or the lead's own model, and says so; the agent is
never sent to look for a model the policy would refuse. `default_effort`
(default `medium`) is each reviewer's default, which the lead may raise by the
effort rubric below but never lower: every reviewer runs at `medium` or higher,
whatever the lead's own effort, unless the model policy caps efforts at `low`. In an
explicit `<stage>.review` plan each effort is a default too, and one above
`medium` (or a `default_effort` above it) is that reviewer's least, which the
rubric only raises: archond cancels a reviewer only on a model the plan does not
name, or above the policy's cap.

`[models] effort_sizing` (default `true` since 1.6.4, global only) sizes every
effort by one rubric. The orchestrator sizes each stage's effort, and every
delegating contract each child's: `low` for lookups, listing, formatting and
mechanical edits, never a review; `medium` for routine changes and reviews of
ordinary, small or trivial diffs; `high` for non-trivial design,
risky diffs and reviews of shared code; `x_high` for hard reasoning, such as root-causing a regression,
concurrency or security analysis, or a fix that failed twice. A reviewer's
effort moves with it, and the lead states the reason in one line. A stage the
plan leaves out, or that a knob or a steer inserts, takes its own effort from
its pipeline, within the policy's cap, rather than the pipeline tier's or the
first stage's, and the built-in stage nudges are served (by `list_pipelines`
and `archon pipelines list`) worded by the rubric. The stage prompts keep 1.4.12's wording, effort floors
included; the contract's reviewer rule says it replaces any floor a stage
prompt names.

To roll back, set `effort_sizing = false` in the global `[models]` and restart
archond (and `archon orchestrator restart`, as a running orchestrator keeps
its prompt across a restart of the same build). New spawns then get 1.6.3's
effort rules, byte for byte: agents see
1.4.12's effort wording, `default_effort` is a floor raised to at least medium
(at least high when the lead rates the change's risk medium or high), and a
`<stage>.review` plan's effort is a floor, so a reviewer below it is cancelled
as it spawns. In-flight spawns keep the rule they were issued: archond records
it with each spawn, so a lead spawned before the switch, and one resumed,
woken or replayed after the restart, is held to its own rule, never the one in
force now, and to the reviewers its contract named, not the item's plan as
edited since. A spawn stored by 1.6.3 is read by its own reviewer and
delegation rule lines, reviewers included; where they tell nothing, no
reviewer is cancelled for its effort or held to a plan's models. A model
policy change the operator makes (`max_effort`, allow or deny lists) still
applies to running leads. `max_effort` caps every effort either way. The default cap is `x_high`; set global
`[models] max_effort = "max"` explicitly to allow `max`.
A repository may only narrow the global cap.

With `effort_sizing` on, archond also sizes the efforts nobody named, as it
writes an item's plan. Effort is the orchestrator's choice: the sizer never
changes an effort a plan sets (a request, retry, `update_item` or steer, or a
`<stage>.review` or workers entry), and never raises one unless
`[models] sizer_max_effort` is set. By default it only lowers the
default-effort stages of mechanical items. It first gives the item a risk class from what the item
records, and nothing else: its tags, its title and brief, its review level and
a known diff size (a `diff:small`, `diff:medium` or `diff:large` tag, or the
size learned from an earlier run of the item). Risk and scope words and diff
size are recorded as inspection cues. Assess what can break and how serious
or reversible the impact would be before choosing review, risk tags and effort.

| Class | The item has | An unnamed effort (default-effort stage) becomes |
| --- | --- | --- |
| `mechanical` | a `docs:`, `style:`, `chore(release)` or `chore(deps)` title, a version bump, or a tag or title word such as `docs`, `changelog`, `lint`, `typo` or `formatting`, with no risk tag and no strict review | `low` |
| `ordinary` | none of the others | the stage's own default effort |
| `elevated` | the `risk:elevated` tag or `review = strict` | the stage's default; at least `high` with `sizer_max_effort` set |
| `critical` | the `risk:critical` tag | the stage's default; `x_high` with `sizer_max_effort` set |

Each plan key is sized from its own stage: a stage that `insert_stage`, a
refresh or a re-shaped pipeline adds starts from the default effort that stage
declares, never from the entry it was filled from. The order of precedence is:
an effort the plan names (a pin) or a learned route's effort is kept; only a
stage default is sized, by the class and the cap. A learned route supplies the
model and its effort stays, so an effort above `max_effort` does
not rule its model out (with sizing off it does, as in 1.6.3). `x_high` is
planned only for Claude Code and Codex models, which run it; any other
provider gets `high`, and the reason says so.

`sizer_max_effort` (global only) is unset by default, and then the sizer
never raises an effort: each stage's ceiling is its own default. Set it, for
example to `"x_high"`, to let the sizer raise default-effort stages of
elevated and critical items up to that effort; the policy's `max_effort` caps
it too, so the cap is the lower of the two. Each entry's reason says which
rule applied (`unchanged`, `default-lowered`, or the raised target). An effort held down by it reads `sizer: critical -> x_high;
capped at high; consider a stronger tier`.

The decision is stored with the plan and never made twice. Each item keeps the
class, its policy signals and inspection cues, and one reason per plan entry (`get_item` and
`archon queue show` list them; a pinned entry reads `sizer: critical ->
x_high; the plan pins medium`), and each attempt records its `risk_class`,
`effort_source` and `effort_reasons`. `archon model-evidence` and the
`model_evidence` tool group attempts by class and source for reading only:
routing never reads the grouping.

- A retry keeps the sizing its item already has. It is not sized again from a
  diff size or a route learned since.
- A steer or an update that changes the title, the brief (a steer note
  included), the tags or the review level sizes again only the stages that
  have not started. A stage that ran keeps its effort and its reason. A
  request that changes none of them sizes nothing again, so a retry's
  `brief_append` leaves the carried sizing as it is until one does. An
  update of a running item that steers a note or a plan and changes its tags
  or review level stores both parts at once, before the note is delivered,
  so no stage starts sized for one part alone. With sizing off, the note is
  delivered first and the rest stored after, as in 1.6.3.
- An update of a plan written by 1.6.3 or while sizing was off sizes
  nothing, so it is taken as 1.6.3 takes it.
- A plan written while sizing was off, or by 1.6.3, has no sizing and gets
  none when it is carried whole, as a restack fix carries its item's plan.
- Changing `effort_sizing` or `sizer_max_effort` and restarting affects only
  plans sized from then on. With sizing off, a stage added to a sized plan
  gets 1.6.3's effort and its attempt records no class.

Three rules decide what a cap lowered later does to a stored effort:

1. At dispatch, with no new plan, only the policy's `max_effort` lowers an
   effort the sizer set. When a run starts, the lowered effort is stored in
   the plan with its reason, so a recovered run reads the same plan; a later
   stage of a running run is held to the policy's cap as it is when that
   stage's agent is reserved, and its attempt records the reason (`; this
   attempt: clipped from x_high to the cap high`) while the stored plan keeps
   what it holds. A lower `sizer_max_effort` alone leaves the plan as it is.
   Recovery of a live run reads its stored plan unchanged and loads no
   repository config. An agent already reserved or sent is issued as it was
   stored. An agent woken in place after an infrastructure failure starts
   from the model and effort it runs and, where the sizer set its effort, is
   held like a new agent of its slot to the stored plan and the policy's cap:
   it is retuned to that before it goes on, a fresh agent that replaces a
   refused wake gets the same, and the attempt records it. A pinned effort
   over the cap still refuses the wake, as in 1.6.3.
2. When a retry, a revision or a re-shape writes the plan again with carried
   entries, each carried effort the sizer set is lowered to the lower of
   `max_effort` and `sizer_max_effort`, with the same recorded reason. With
   `effort_sizing = false`, only `max_effort` lowers it.
3. A pinned effort above `max_effort` is refused, as in 1.6.3, in every case.
   A pin is never lowered silently.

In the same two places a sized `x_high` whose model has since moved to a
provider that runs none (a tier resolved again at dispatch, a model a steer
named) is lowered to `high`, and the reason says which provider. An effort
the plan pins is left as it is there too. A new agent, or a replacement of a
lost one, never runs a sized effort above what its item's stored plan holds
for its slot when it is reserved, so a quota move that lowered the plan
holds in a running daemon as it does after a restart.

`auto_repair` (default `true`) covers a run that fails only because the gate
refused the review or the ship record it owes (a delta read not anchored, a
mistyped reviewer id, no review object, an unreadable verdict, an invalid ship
record), or because archond refused to deliver something the record stage can
fix in its own worktree (uncommitted changes, a tree that is not the record's,
files that must not ship, a commit under a foreign identity or with an
attribution trailer). archond then
queues one retry of the item in the same worktree and branch, with a repair
note in the brief that quotes the refusal and asks only for what was refused:
a new ship record read after the last commit when only the record was refused,
leaving the committed work as it is; a new review when the review was refused;
a fix of what the delivery named, committed under the repository's own
identity. It asks for a reviewer again only when the stage owes one. The feed
says so and the item's history keeps the failed run. A second refusal fails the
item with both reasons. Coverage, verdict and identity rules are unchanged: a
commit under a foreign identity is still refused at the next delivery, and a
cancelled or steered run is never repaired.
It also covers a build whose approved-intent `requirement_results` were
missing or malformed: the repair note asks for the result again, in the shape
the stage contract shows, without redoing committed work.
Set it to `false` to retry such items by hand with `retry_item`.

`independent_acceptance` (default `false`) controls approved-intent
acceptance when no permitted, connected model apart from every builder can
judge it. Approved reference images need a vision model. Off, the strongest
permitted model judges it, and readiness says `acceptance: not independent`,
including a live design item's pinned judge when it shares a builder's model
or vendor. A builder is every work or team stage's agent and, for a lead that
may delegate builders, every model its worker policy permitted them, a whole
tier standing for its catalog models. Turning this setting on refuses these runs.

```toml
[review]                       # reviewers with no explicit <stage>.review plan
default_tier = "balanced"
default_effort = "medium"      # the default; reviewers never run below medium
prefer_other_provider = true
auto_repair = true             # one automatic retry when the review, ship record, requirement results or a fixable delivery is refused
independent_acceptance = false # true: refuse intent acceptance with no model apart from every builder

[models]                       # optional: leave it out to allow every ready model
allow = ["claude-code/claude-opus-5-5", "codex/gpt-6.1-terra"]
max_effort = "high"            # default x_high; max must be explicitly allowed
# max_default_tier = "strong"  # the highest tier a default picks (the default)
# provider_weights = { "claude-code" = 7, codex = 3 }   # route tier-only choices by share
# default_provider_weight = 1  # a provider the table leaves out (the default; 0 = never)
# reserve_percent = { orchestrator = 15, interactive = 10 }   # quota stages leave (the defaults)
# interactive_providers = ["claude-code"]   # providers someone uses by hand; global only
# effort_sizing = true         # the default; false: 1.6.3's effort rules and reviewer floors; global only
# sizer_max_effort = "x_high"  # unset: the sizer only lowers; set: it may raise default efforts up to this; global only
# pacing_margin_percent = 10   # warn once a window's used % runs this far past its elapsed % (the default); global only

[limits]
max_parallel_agents = 8        # running stage agents (default 8); 0 = unlimited
max_per_repo = 2
budget_usd_daily = 50.0
# budgets_enabled = false      # no dollar budget is enforced at all; spend is still recorded
min_free_gb = 10               # nothing new starts below this much free disk; 0 = off
# max_load_per_cpu = 1.5       # nothing new starts above this 1-minute load per CPU; unset = off
# min_available_memory_gb = 2.0   # nothing new starts below this much MemAvailable; unset = off
[limits.per_pipeline]
adaptive = 3

[worktrees]
auto_gc = true                 # archond collects finished runs' worktrees itself
cache_after = "1h"             # then deletes the build caches of succeeded or cancelled items
gc_after = "7d"                # and removes worktrees without uncommitted changes
cache_dirs = ["target"]        # only these caches; unset = target, node_modules, .venv and similar build output
item_cache = true              # each item builds in its own cargo target dir, deleted when it ends
lean_builds = true             # no incremental state, line-table debuginfo (dev and test)
shared_cache = false           # true: one cargo target dir per repository instead
shared_cache_after = "14d"     # idle shared caches go; never while a run is live
pressure_after = "1d"          # shorter ages while dispatch is held for disk space
docker = "docker"              # tears down the Compose stacks agents leave in worktrees

[artifacts]                    # files stages publish; read by item id later
max_file_mb = 256
max_item_mb = 1024
keep_after = "14d"             # after the item settled; "0s" disables expiry

[storage]
retention_days = 14            # settled items' history, reports and daemon log age; 0 disables age expiry
log_max_mb = 10                # rotate detached daemon logs by size; 0 disables size rotation
log_max_files = 3              # archives in addition to the active log; 0 disables count limit
```

Keys the example above leaves out, with their defaults (a `0` cap or budget is
off):

```toml
[aether]
# socket = "/run/user/1000/aether.sock"   # shared mode only: the operator's daemon socket
# address = "127.0.0.1:7777"   # shared mode only: TCP instead of the Unix socket
token_env = "AETHER_TOKEN"     # the variable holding the token for `address`

[orchestrator]
name = "Archon"                # the orchestrator's name in Aether
# instructions_file = "~/orchestrator.md"   # appended to the built-in prompt
trigger_coalesce_ms = 2000     # triggers within this window wake it once
validate_before_handoff = true # validate a user-facing build before calling it ready
compaction_tokens = 160000     # compact at this context size; 0: the model's own threshold
idle_compact_after_minutes = 50 # compact an idle, large context before its cache expires; 0: never
quiet_info = true              # stage `info` messages ride with the next wake, at most 30 min late plus the coalescing window
refresh_on_upgrade = true      # replace a generation an upgrade outdated at its next idle moment

[models]
# deny = ["codex/gpt-6.1-terra"] # never used, whatever `allow` says

[limits]
max_active_runs = 0            # runs going at once; 0 = unlimited
budget_usd_per_item = 0.0      # one item may spend this much; 0 = no cap
budget_usd_total = 0.0         # all spend ever; 0 = no cap
count_estimated_cost = true    # API-equivalent estimates (such as Codex usage) count toward budgets
infra_retries = 1              # retries after an infrastructure failure, per stage run; the first wakes the failed agent in place
stall_minutes = 20             # stage watchdog: minutes a `running` agent tree may go without an event or live engine; with the hang guard on it stops nothing itself; 0 = off
stall_fallback_minutes = 45    # the same silence when Aether does not report `engine_alive` (older Aether)
hung_tool_minutes = 20         # a stage lead's tool call open this long with no event of the agent: interrupt and wake it once, then stop the stage (with the hang guard on, only once the tree also showed no progress for hang_minutes); 0 = off (stall_minutes = 0 turns it off too)
hung_check_minutes = 60        # the same for a known long check (`make ci`, `cargo test`, ...); never less than hung_tool_minutes
hang_minutes = 30              # stage hang guard: stop a stage none of whose agents showed progress this long; 0 = off
# [limits.per_pipeline] sets the most runs of one pipeline at once (see above)

[autonomy]                     # the knobs, their defaults and the ceiling
# default = { review = "standard", proposal = "off", report = "off", merge = "manual", tools = "guarded" }
# max = { merge = "manual", tools = "guarded" }   # the ceiling only the operator raises; values in ARCHITECTURE §18.1

[dispatcher]
tick_secs = 15                 # how often the queue is scanned
inbox_unread_after = "15m"     # an inbox item a running stage's agent leaves unread this long warns in get_item and status

[chat]
show_progress = false          # no effect: `archon log` shows progress
history = 30                   # no effect: `archon chat` replays what the phone shows

[update]
check_on_launch = true         # `archon`, `archon tui` and `archon chat` look for a newer Archon or Aether and offer to update
cache_for = "1h"               # reuse a recent answer and retry a failed check after 10 minutes
auto_update = false            # confirm the full update automatically on launch or with `archon update`

[worktrees]
# root = "~/archon-worktrees"  # unset: <data>/worktrees
branch_prefix = "archon/"      # run branches are named <prefix><id>-<slug>

[lavish]
binary = "lavish-axi"          # the Lavish command

[design]                       # live design sessions (design-sessions.md)
enabled = true                 # true allows `proposal = live`; false refuses it
browser = ""                   # path to Chrome or Chromium; empty finds one
browser_sandbox = "required"   # "required", or "off" (adds --no-sandbox; the UI shows a badge)
max_sessions = 2               # live headless browsers on this host

[github]
binary = "gh"                  # the command `github_reply` posts with
```

[Live design sessions](design-sessions.md) are enabled by default and run only
for items with `proposal = live`. Set `[design] enabled = false` to turn them
off. With it off, `proposal = live` is refused with a clear message and a
running live stage fails with "design sessions turned off". Serve all preview
assets through the item's registered dev-server origin. Verifying socket
ownership requires a Linux daemon host
with access to the dev server’s `/proc` records. Remove nonempty `[design] allow_hosts` lists from
`.archon/repo.toml`.

In `<repo>/.archon/config.toml`, `[repo]` takes `ship = "pr"`, `base_branch = "main"` and
`default_pipeline = "direct"`, and `[pipelines]` takes `disabled = ["adaptive"]`,
a list of pipelines items in that repository may not name.

Each item's cargo target directory (`<data>/cache/<repo>/items/<item>`) is kept
across its retries and deleted when the item reaches a final state; `archon
gc` sweeps ones whose item is final or gone. A repository sets `[cache]
item = false`, `shared = false` or `lean = false` in `<repo>/.archon/config.toml`
to opt out of the per-item directory, the shared one or the lean profile. Cargo
locks a shared target directory, so parallel builds of one profile queue on it.

The lean profile is a `.cargo/config.toml` archond writes above the
repository's worktrees: `[build] incremental = false` and `debug =
"line-tables-only"` for `[profile.dev]` and `[profile.test]`. A repository's
own `.cargo/config.toml` wins for the keys it sets, but archond's `[profile]`
beats the one in `Cargo.toml`: set `[cache] lean = false` to keep full
debuginfo. New work already holds below `[limits] min_free_gb`.

Filesystem ages retain the existing duration syntax. Set `gc_after`,
`cache_after`, `shared_cache_after` or `artifacts.keep_after` to `"0s"` to
disable that expiry, including pressure GC. `pressure_after = "0s"` disables
pressure acceleration. An explicit `archon gc --older-than 0s` still requests
immediate collection; dirty worktrees remain protected unless `--force` is
explicitly requested. `keep_on_success = false` still permits normal cleanup
immediately after shipping.

`[storage]` uses integer days, matching Aether's retention setting. It applies
to Archon's owned report/Lavish snapshots after both the item and report have
been quiet for that long. Live or recently settled items, unfinished or recent
runs, open reports, open gates, pending questions and stack fixes are protected.
Original source pages are never removed. The existing store prune leaves an
item's owned snapshot to filesystem GC; metadata and orphan cleanup retain
their existing 7-day policy. Disabling `worktrees.auto_gc` also disables the
periodic report pass; online `archon gc` still applies it. Offline GC collects
workspaces, caches and artifacts only, leaving reports for the daemon.

Detached `archond.log` rotates while the daemon runs, keeping the active file
and three archives by default. Rotation applies size, archive count and age
limits independently; `0` disables each corresponding limit. Foreground daemon
output remains on its configured stdout/stderr. Storage config validation
allows `retention_days` 0..36500, `log_max_mb` 0..1048576 and `log_max_files`
0..1000. `retention_days` also bounds SQLite history as described above, while
outcomes, lesson uses and the spend budgets still count stay.

`archon status` and MCP `queue_status` show allocated bytes by storage kind,
including database WAL/SHM and the startup log beside the socket, plus the last
GC that freed data. Filesystem readings are cached for up to one minute and
invalidated after GC. Unknown sizes report the read error. Symlinks are counted
without following them. Bench results live in independently selected output
roots and are not swept or measured by the daemon.


To run Archon on your own `aetherd` instead, set `[aether] mode = "shared"`.
In shared mode, `archon setup` adds the `archon` MCP server to your
`~/.config/aether/config.toml`, and every agent of that daemon then sees
Archon's tools. The ones that change Archon answer only the current
orchestrator, which needs `send_caller_meta = true` on that registration
so that Aether names the calling agent. `archon setup` writes the line,
and never edits a registration that is already there: if yours lacks it,
`archon doctor` fails and says so, and the
[guide](guide.md#after-upgrading) has the fix. Answering a gate or
question with `/answer <n> …` in the orchestrator's chat is off in shared
mode, because a client holding that daemon's `[listen]` token is the same
`user` actor as you; see the
[guide](guide.md#answering-in-the-orchestrators-chat).

`[aether] host_context = "full"` is the default. Opt in to lean context for
new agents with:

```toml
[aether]
host_context = "lean"
```

On Claude Code, lean context removes the Skill tool and host MCP servers
outside Aether. Aether's MCP server (including Archon's tools), built-in
tools, CLAUDE.md, hooks and settings remain available. Codex ignores this
setting. Archon applies it to the orchestrator, run nodes and stage agents;
Aether's `delegate` tool inherits it for helpers unless explicitly overridden.
It is fixed at agent creation: existing and resumed agents keep their context.
Restart the orchestrator to change its context. There is no per-stage override.

Archon sends lean only when Aether advertises the `host_context` feature;
protocol 17 alone does not imply support. An older Aether gets full context,
with a daemon log warning and a warning in `archon doctor`. Pending lean
requests fall back to full if support disappears, with one warning per
changed stage or node. If Aether already accepted the lean request and
rejects its changed replay, Archon fails the stage visibly or advances the
run node to a new generation. Existing agents keep their original context.
Doctor shows configured and effective context for new agents. Stage records
retain the effective policy, and `model-evidence` groups lean and full
separately for Claude Code; Codex stages record full. Full stays the default
pending a quality benchmark.

A relative path in the config, such as `[worktrees] root`, is relative to
the directory holding `config.toml`, and `~/` expands to your home
directory. The daemon runs in Archon's data directory, so it never depends
on where you started it.

Each repository can lower these limits in `<repo>/.archon/config.toml`. The
full reference is in [`docs/ARCHITECTURE.md` §9](ARCHITECTURE.md#9-configuration).

The orchestrator reads your code in mirrors: for every registered
repository, `archond` keeps a clone at `<data>/orchestrator/repos/<name>`,
checked out at the base branch, read-only and with no remote, and refreshes
it when an item finishes and when you write. A mirror shares the repository's objects
through hard links when both are on one filesystem, so it costs about one
more checkout; on another filesystem it is a full copy. A repository whose
own `[models]` refuses the orchestrator's model gets no mirror.

`archond` posts every finished item to your feed itself and wakes the
orchestrator for a success, a failure, a blocker, an item tagged `notify`
or one a GitHub thread asked for; every wake is a whole orchestrator turn
that you pay for. A routine success waits, up to five minutes, while other
items are queued or running, so one wake reports them together. The success
wake is what shows a finished item in the terminal UI. If you follow Archon
in `archon chat` instead, set
`wake_on_success = false` under `[orchestrator]`: a routine success then
reaches the orchestrator with its next turn
([guide](guide.md#when-the-orchestrator-is-woken)).

Before the orchestrator calls a user-facing build ready to try, it queues an
independent validation item and reports that item's outcome
([product journeys](journeys.md#before-a-hand-off)). Set
`validate_before_handoff = false` under `[orchestrator]` to have it relay
the build's success as is.

A stage's `info` message does not wake the orchestrator: it rides with the
next wake, or wakes it by itself once it has waited 30 minutes and then the
`trigger_coalesce_ms` window. A relay still wakes it after that window
alone; an escalation or a question is urgent and wakes it at once, skipping
the window. `quiet_info = false` makes every message wake it. News too large for one trigger goes out in several, in order. The
orchestrator compacts its context at `compaction_tokens` (from 100,000 to
200,000, within every orchestrator model's window) when the connected Aether serves a
per-agent threshold (its `compaction_tokens` feature); an older Aether keeps
the model's own threshold. The threshold is set when a generation is created,
so a change reaches the next generation. When it has been idle for
`idle_compact_after_minutes` with more than half that threshold in context
(half of 160,000 when `compaction_tokens = 0`), Archon asks Aether to
compact it once, before the hour-long prompt cache expires, so the next wake
does not rewrite the whole context. 0 turns either part off. After an upgrade
that changes the orchestrator's prompt or tools, Archon starts a fresh
generation at its next idle moment, with the same hand-off as `archon
orchestrator restart`: it waits until the orchestrator has waited for mail,
unpaused, for two minutes with no news due. A failed refresh is retried
every ten minutes while the orchestrator stays idle, and the feed says so
after three failures; a refresh stopped halfway is finished with a fresh
generation, never a checkpoint restart of the outdated one. Until it
happens, `archon status` shows `upgrade refresh (prompt) delayed:` and the
reason (the idle moment it waits for, or the latest failure) where it used to
show `prompt outdated`; if the refresh stopped the old generation and its
successor cannot start, it shows `not running; upgrade refresh delayed:` and
the latest failure. Stored records that disagree about the orchestrator's
generation count as a refresh stopped halfway. `refresh_on_upgrade = false`
turns it off. Like a manual restart, it can still meet a wake Aether starts
in the same instant.

The helper agents the orchestrator delegates to
([guide](guide.md#what-the-orchestrator-does-without-queueing)) work in a
mirror or in a scratch directory, never in your checkout. A helper is held
to `[models]` narrowed by the `[models]` of the repository whose mirror it
reads, and to `[models]` alone when it reads none. It may delegate once
more, and no deeper ([`max_delegation_depth`](#structural-limits)).
Helpers' spend counts toward the daily and total
budgets. `max_parallel_agents` and the other caps count stage agents
only (a pipeline with a team stage needs a cap of at least 2, and is refused at
enqueue under a lower one), so the orchestrator is told to keep its helpers within them. If your
Aether config sets `[scheduler] run_budget_usd`, Archon's instance inherits
it, and it is cumulative: once the orchestrator's run has spent it, Aether
refuses every delegation until `archon orchestrator restart`.

## Operator authority

```toml
[authority]
github_may_loosen = true   # default: a verified GitHub operator may approve a loosening change
```

With `false`, a request from GitHub can only tighten settings; one that would
loosen them is refused instead of asked. Chat is unaffected. See
[operator authority](operator-authority.md).

## Merging without a question

A repository's `grant_merge` lets the orchestrator's `request_merge` merge a
reviewed pull request with no question. Pending checks (none failed) make
archond wait, up to 60 minutes, and merge once they are green; a failed
check or the timeout asks you instead. If you turn `grant_merge` off
meanwhile, archond asks you instead of merging.

`merge_waive_checks` is a list of base branch names, empty by default, for
which that wait is skipped: a reviewed pull request into a listed branch
merges at once under `grant_merge`, and the result says the checks were
waived, even when a check failed. It is operator only and never covers a pull request whose head
changed after review. Set it with
`/archon set --repo NAME merge_waive_checks=next`; adding a branch asks you
to confirm, and an empty value clears it.

## Structural limits

These `[limits]` keys bound shapes rather than spend. Each default is the
value earlier releases fixed, and each has a ceiling the daemon will not
go past:

```toml
[limits]
max_delegation_depth = 2         # 1..=4
peer_messaging = true            # false: no peer-messaging offer in a lead's contract
max_stage_timeout_minutes = 1440 # 1..=43200; deprecated, stops nothing
learned_stage_timeouts = false   # deprecated, stops nothing
refresh_stage_timeout_minutes = 30 # 1..=43200; deprecated, stops nothing
max_agent_messages = 20          # 1..=200; questions are exempt
clarification_timeout_minutes = 30 # 1..=43200
initiative_members = 16          # 1..=64
initiative_contract_bytes = 2048 # 1..=16384
```

- `max_delegation_depth`: how many delegations below a stage agent or the
  orchestrator an agent may be. 2 lets a child delegate once more; 1 makes
  every child a leaf. Every level adds agents that run outside
  `max_parallel_agents`. The orchestrator's prompt and each delegating
  stage's contract state the configured depth.
- `peer_messaging`: a measurement switch, `true` by default, read from
  Archon's global `config.toml` only. The contract of a lead that may start
  workers offers, as the lead's choice, to let its builders talk: the lead puts
  the Team coordination rules into each builder's instructions and sends each a
  roster message with Aether's `send_message`. With `false` the contract omits
  that offer and the roster guidance; builders may still be started. It lets a
  benchmark compare talk on and off without a separate pipeline.
- Stages have no wall-clock time limit. The **hang guard**
  (`hang_minutes`, above) stops a stage only when no agent of its tree, its
  lead or any agent it delegated to at any depth, has shown progress for
  that long. Progress is any Aether event archond's fleet stream hears of
  those agents that reflects work, such as a turn, a tool call or result,
  model output, or a child's task changing state. Lease renewals and delivered
  mail do not count. Archon checks for fresh progress before cancellation.
  A tool call still open counts as progress up to its own limit
  (`hung_tool_minutes`, `hung_check_minutes` for a known long check), and a
  tree waiting on the operator (a gate or question) or held by Aether (an
  approval, a quota, an inspection) is never stopped. The stage watchdog
  (`stall_minutes`, `hung_tool_minutes`) stops nothing on its own while the
  guard is on: a lead hung in a call is interrupted and woken once its tree
  has shown no progress for the window, and if it hangs again the guard
  stops the stage. A stop fails the stage
  with `agent stalled: stopped by the hang guard after no progress for N
  min (limits.hang_minutes = W); last activity: ...`, an infrastructure
  failure `infra_retries` retries and `archon queue retry` can retry. A
  restart of archond starts every tree's watch over. Stage minutes stay
  visible in `get_item` and `timing_report`; an item's own `deadline`, set at
  enqueue, still binds.
- Deprecated, still accepted so old configs load, and enforcing nothing:
  `max_stage_timeout_minutes` (bounds the `stage_timeouts` an item may give
  at `enqueue`, `update_item`, `steer_item` or `retry_item`),
  `learned_stage_timeouts` (shortens the expected minutes from three times a
  learned p90; `run_plan` still reports them as `settings[].learned_timeouts`)
  and `refresh_stage_timeout_minutes` (a refresh stage's expected minutes).
  A pipeline stage's `timeout_minutes` and an item's `stage_timeouts` are
  expected durations, shown in plans, never deadlines.
- `clarification_timeout_minutes`: how long a stage holds work dependent on an
  unanswered question before recording its fallback and proceeding. An active
  operator directive with `clarifications=proceed` records the choice at once,
  and so does a question no orchestrator can answer (none created, not
  running, or blocked on a spent quota), with that reason.
- `max_agent_messages`: the counted `message_orchestrator` calls one stage agent
  may make in its lifetime (questions are uncapped), and the messages one run node's inbox may
  relay. Each message is an orchestrator turn. Past it an agent keeps 3
  escalations in reserve and one reply to each orchestrator message or
  steer note, and the orchestrator is told once that it reached the cap.
- `initiative_members` and `initiative_contract_bytes`: an initiative's
  size. The contract is in every member's stage contract, and is sent
  whole to running members whenever it changes.

The daemon learns p90 from the most recent completed attempts still in the
store, up to 100 per pipeline, stage and effort. It snapshots p90 at reservation
and sends one `stage_overrun` news event if the running attempt exceeds twice
that duration. This news is available with either timeout setting.
Hold time before a delayed retry is excluded when its start time is recorded.

Others stay fixed. `MAX_DIRECTIVES` caps the operator directives in force
at once at 20, each at most 500 characters (`MAX_DIRECTIVE_CHARS`); expired
ones do not count. A directive past the cap is refused with the ids of the
oldest ones and of those that lapse soonest, so you can clear one with
`archon autonomy clear <id>`. `archon status` shows the count as
`directives: 17/20 in force`.

`archon autonomy` (and the orchestrator's `autonomy_policy` tool) lists
every structural limit with its value, default, ceiling and source:
`default`, `set in config.toml [limits]`, or `fixed`.

The pipeline format's own bounds (32 stages, `fan_out`
16, `max_loops` 10) are the same everywhere, so a pipeline that loads on
one installation loads on all ([pipelines](PIPELINES.md)). The git-identity
rules, workspace placement, model policy, budgets, review evidence and
gates are protections, not sizes, and no configuration turns them off.

## Learning

```toml
[learning]
enabled = true
distill_every = 20
distill_daily_budget_usd = 3.0
explore_rate = 0.1
holdout_rate = 0.0
retire_min_uses = 20
```

Learning keeps an outcome for every finished run: its result, its stage
attempts with what their delegated agents cost, and the corrections it drew
later, among them what GitHub says of the pull request `archond` delivered
(merged, closed, or sent back by a reviewer; read every 10 minutes for 14
days). Runs that finished before you updated are imported in small batches
in the background; their diff sizes stay unknown.

Omitted stages use conservative Wilson quality bounds, with a small cost penalty,
within the model policy. Evidence is grouped by repository, pipeline content revision,
review level, stage, task class (`task:<class>`, otherwise `general`) and known diff
size (`diff:small`, `diff:medium`, `diff:large`). Explicit choices stay explicit.
`explore_rate`, from 0 to 0.1, bounds experiments with ready, allowed models from
Aether's catalog, including models with no history. The item ID makes the choice
replayable. Choices with at least five samples whose upper quality bound falls below
the incumbent's lower bound are excluded from exploration. `lessons why` explains
the bounds, sample size and context; five wins are not proof of equivalence.

`distill_every` (1..100) counts new outcomes per repository before a $1 errand.
At most one distillation is queued or running per repository. Across repositories,
`distill_daily_budget_usd` reserves the full errand budgets per UTC creation day;
the default is $3, and 0 disables new distillations. With `budgets_enabled = false`
a positive reservation does not limit them; 0 still disables them. Imported history informs routing
and statistics but is never distilled, avoiding upgrade spending bursts.
Proposed lessons and pipelines wait for operator acceptance; inspect pipelines with
`archon pipelines proposals [name]` before `archon pipelines accept <name>`.

`holdout_rate`, from 0 to 0.2 (default 0, off), withholds that share of lessons a
contract would carry, chosen by a stable hash of the lesson and item IDs, so every run
of an item gets the same answer. Each run records which lessons it was given and which
it was denied; `archon lessons stats` reports the win rates of both once each has 20
scored runs. Held-out runs contribute to the baseline and pinned lessons are never
held out. After `retire_min_uses` scored uses (a positive integer, default 20), learned
advice at or below its baseline retires. The baseline is the same lesson's held-out
win rate once that arm also has `retire_min_uses` scored runs, and 50% until then.
Pinned and operator-accepted lessons are exempt. `archon lessons stats` shows the
running daemon's sample floor.

Recording near-identical advice of the same kind and scope reuses the existing
lesson for learned advice. For an operator add, Archon names the existing lesson
and lets the operator decide whether to edit it. Existing clusters still contribute
at most one lesson per contract.

`enabled = false` stops new learning and cancels queued distillation errands on the
next maintenance pass. Recorded evidence stays readable, including offline lessons
commands. Config is loaded into daemon memory; restart after editing it.
Outcome costs are provisional at finish and read from the current spend ledger,
including later provider settlement. Missing outcomes are reconciled in recurring
bounded scans; malformed history gets a diagnostic skip marker instead of blocking
later runs.

## Integration branch verification

A repository with an integration branch (`integration_branch` in its
`.archon/repo.toml`, or `archon repo set --integration-branch`) has that
branch verified by `archond`, off every item's path. It reads the branch's
head every `poll_every` and verifies it once `batch_merges` merges have
landed since the last verified head, or once the head has stood still for
`idle_after`. When the repository ships pull requests and GitHub runs check
runs on the commit, those decide; they are read again on every look while
the head stands, so a rerun that turns them is followed. Otherwise
`archond` runs `[checks] full` in its own checkout of the branch
(`<data>/integration/<repo>`, its output in `<repo>.log` beside it), under
`nice`, one run at a time per host. It
runs the registry's full check (`archon repo set --full-check`), or the one
in the registered repository's committed `.archon/repo.toml` once the
operator confirmed its exact text with `archon repo set --confirm-full-check
'<command>'`, until the file changes; an untracked or uncommitted copy runs
nothing.

```toml
[integration]
enabled = true                 # the default; false never verifies an integration branch
poll_every = "60s"             # how often the branch heads are read
batch_merges = 3               # verify after this many merges since the last verdict
idle_after = "10m"             # or once the head has not moved for this long
full_timeout = "2h"            # a full check running longer is ended and counts as red
# slot_lock = "/tmp/archon-full-check-<uid>.lock"   # the default; one full run per host
```

A red head is bisected over the merges since the last green commit (with
none recorded, since the branch left the release branch), each probe one
more full run, to the first merge that fails. A bisection cut short (a
restart, a failed probe, GitHub checks still running on an older merge) is
resumed on the next look. Archon then queues one fix item onto the
integration branch at high priority, tagged `integration-fix`, naming that
merge and carrying the end of the failing output (for GitHub checks, the
failing job's log), and tells you.
No second fix item is queued while that one is open. `archon status` and
`queue_status` show each integration branch: green, red, verifying or
pending, its last green commit and the merges since.

`archon promote <repo>` (or the orchestrator's `promote` tool) moves the
integration branch into the release branch. It is refused, with the reason,
unless the full check is green on the branch's exact head as `origin` has it
now. It opens or reuses the pull request from the integration branch to the
release branch, merges it with a merge commit (only at that head, and only
while none of the pull request's own checks fails or runs), then
fast-forwards the integration branch to the release branch, never forced.
When the merge commit's tree is the verified one it keeps the green verdict
and is not verified again; a release-side change that alters it is verified
anew. An
orchestrator's call merges only under the repository's `grant_merge`;
otherwise it stops at the open pull request and asks you to run
`archon promote`. The release hook, for example a tag command, then runs once
in `archond`'s checkout at the merged commit, in the host's build slot; how it
ended is part of the result, and a failing hook undoes nothing. It is trusted
as the full check is, but decided just before it runs: the registry's
(`archon repo set --release-hook`), or `[checks] release` in the
`.archon/repo.toml` the merge commit itself holds once the operator confirmed
its exact text with `archon repo set --confirm-release-check '<command>'`.
The registered checkout's `HEAD` never speaks for the merge, and an untracked
or uncommitted copy runs nothing.
When a merge queue or branch rule holds the merge, promote again once it
landed: that call finishes the promotion, realigning and running the hook.

## Remote access

```toml
[remote]
address = "127.0.0.1:8378"
allow_remote = false
max_connections = 16
max_http_connections = 128
```

The mobile web app's listener ([remote.md](remote.md)). It is off until
`archon remote setup` or `archon remote enable` switches it on; these keys
only say where it binds once on. `address` is `host:port`; a non-loopback
host is refused unless `allow_remote = true`, and the listener speaks plain
HTTP either way, so publish it with `tailscale serve` or a TLS proxy.
`max_connections` caps upgraded WebSocket sessions (default 16).
`max_http_connections` caps HTTP connections, including static files,
API requests and WebSocket handshakes (default 128 when both keys are
omitted). An explicit `max_connections` also sets the HTTP cap unless
`max_http_connections` is set, preserving existing configurations.
Both keys accept 1 to 1024. Use at least 128 HTTP slots to give a proxied
page load of about 100 files room for API requests and handshakes.

An idle HTTP keep-alive connection releases its slot after 3 seconds.
When the HTTP cap is reached, archond answers `503` with `Retry-After: 2`
for `/api` and `/ws`. A refused page navigation gets a busy page that
reloads itself after a jittered delay of 2 to 30 seconds. A change takes
effect when archond restarts.

## Push notifications

```toml
[notify]
on = ["gate", "question", "failure", "blocked", "pr_checks", "budget"]
command = ["ntfy", "publish", "--title", "archon", "mytopic"]
# or: webhook = "https://ntfy.sh/mytopic"
min_gap_secs = 60
```

Nothing is sent until `command` or `webhook` is set; set one, not both. `on`
lists the kinds sent and defaults to all six: an operator gate opening, a
question waiting, an item failing, an item blocked or ending in need of you,
a delivered pull request's checks failing or never starting, and a budget
holding new work.

Each event is one JSON object: `{"kind", "id", "title", "line", "at"}`. `id`
is the item (a question about no item gives its `q_…` id, a budget hold
`budget`), `title` the item's title and `line` a sentence Archon writes. It
never carries a brief, a stage summary, a question's text or a secret.
`command` runs without a shell with the event on stdin; `webhook` POSTs it as
`application/json` through `curl`, which must be on `PATH`, with the URL
passed on curl's stdin, taken literally (no `[]` globbing), so no process
listing shows it; curl's own error output is not logged, since it may quote
the URL. At most one event of a
kind goes out per `min_gap_secs` (0 to 86400); later ones are skipped and
logged. A notifier that fails or runs over 30 seconds is logged as a warning
in `archond`'s log and changes nothing else.

## Disk use

Every item that works on a repository runs in its own git worktree, by
default under `~/.local/share/archon/worktrees/<repo>/<item-id>` on Linux
(`[worktrees] root` moves it), and each role of a team stage gets one more.
A worktree is a separate checkout, so it has its own build directory and
shares none with your checkout or with other items. For a large Rust project
one item's `target/` can reach tens of gigabytes, and several items running
in parallel multiply that.

Archon gives the space back in steps, and stops starting work before the
disk is full:

| Setting | Default | What it does |
| --- | --- | --- |
| `[worktrees] auto_gc` | `true` | `archond` collects by itself: when it starts, every 30 minutes, and when low disk space holds dispatch. `false` leaves collecting to `archon gc`. |
| `[worktrees] cache_after` | `"1h"` | This long after an item's last run finished, the build caches in its worktree are deleted, once the item succeeded or was cancelled. A failed item keeps them, and every other ignored file, for its retry. Source files, uncommitted changes and commits stay. |
| `[worktrees] cache_dirs` | unset | What counts as a build cache. Unset: the ignored directories `target`, `dist`, `build`, `.venv`, `venv` and `.tox` at the top of the worktree, and `node_modules`, `__pycache__`, `.pytest_cache`, `.mypy_cache` and `.ruff_cache` at any depth, but none inside `.archon/` or inside another ignored directory. Other ignored files such as `.env`, `.archon/reports/`, bench results or a local database stay. `["target"]`: only ignored files under `target/`. A path under `.archon` is refused. |
| `[worktrees] gc_after` | `"7d"` | This long after an item's last run finished, its worktree is removed. A worktree with uncommitted changes is kept; [three kinds of directory](#what-is-deleted-with-uncommitted-work) are not. |
| `[limits] min_free_gb` | `10` | While the data directory's or the worktree root's filesystem has less free space than this, in GiB, no item and no stage agent starts; running agents finish. `0` turns the check off. |
| `[limits] max_load_per_cpu` | unset (off) | While the host's 1-minute load average (`/proc/loadavg`) divided by the CPU count is above this, no item and no stage agent starts; running agents finish. Dispatch resumes once load is below 90% of the limit. Must be positive; remove the key to turn the check off. Off by default so a busy build machine is not held unless you choose a limit; `1.5` is a sensible start. `archon status` and each waiting item show the measured load and the next step. Without `/proc` (not Linux) the check cannot run and does not hold; `archon status` says so. |
| `[limits] min_available_memory_gb` | unset (off) | While `MemAvailable` in `/proc/meminfo` is below this, in GiB, no item and no stage agent starts; running agents finish. Dispatch resumes once it is 10% above the limit. Must be positive; remove the key to turn the check off. `2.0` is a sensible start. A failed `/proc` read is logged and shown in `archon status`; the hold stays as it was. |

Ages are a number and a unit: `90s`, `30m`, `12h`, `7d`, `2w`. Apart from
this, the worktree of a run that shipped in the `pr` ship mode is removed
as soon as it has shipped, unless `[worktrees] keep_on_success = true`.
`archon status` shows the free space and whether dispatch is held.

`archon gc` runs the same collection now and prints what it removed and what
it skipped:

- `--older-than <age>` removes worktrees that long after their item's last
  run finished, instead of `gc_after`.
- `--force` also removes worktrees with uncommitted changes, which are then
  lost. It is not what guards the directories listed below: those go
  without it.
- `--preview` lists the worktrees gc would remove and the build output it
  would delete from the others, and deletes nothing. It does not list shared
  build caches, artifacts or report snapshots.
- `--offline` collects without `archond`, which must not be running, for a
  disk too full to start it. Without the flag, `archon gc` does the same
  when no `archond` answers.

It removes build caches, the worktrees and scratch directories of finished
items, and what a fresh retry or a team run set aside. It never touches an
item that is still queued or running, your own checkout of the repository,
any branch or commit, or the published copies of reports. It deletes no
caches from the worktree of a failed item, which a retry runs in again: only
`gc_after` removes that worktree.

When a pass removed a worktree, it then has Aether delete the workspaces
Aether made for the agents a stage delegated to, and runs `git worktree
prune` in the repository. If Aether is not running or is too old, gc says
so ("Aether's storage cleanup did not run") and still succeeds; the next
pass that removes a worktree asks again. `--offline` only prunes git.

The store bounds itself too. Every 10 minutes `archond` deletes the history
of items settled more than `[storage] retention_days` ago (14 by default,
`0` keeps everything): their runs, stage runs, gates, spend and steering
records, and feed entries the feed never shows. It waits at least 14 days
and at least `[artifacts] keep_after`, and keeps an item while its worktree,
a copy a fresh retry set aside or its published artifacts are still on disk, a report or open question names it, or a budget still
counts its spend. What Archon learned from finished runs (outcomes and
lessons) is kept, and so is the total spend. The SQLite write-ahead log is
cut back to 4 MiB. The data directory is readable by you alone (`0700`,
the database files `0600`), including an existing one, which `archond`
tightens when it opens it. A data directory with mirrors in it can be
deleted with `rm -rf`.

### What is deleted with uncommitted work

Keeping uncommitted changes protects the worktree an item's agents work
in, and each role's worktree of a team run. These directories are deleted
whole, with whatever is in them, with or without `--force`:

- What was set aside: the earlier worktree that `archon queue retry --fresh`
  moved out of the way, and a role's worktree that a team run moved aside.
  Each goes `gc_after` (or `--older-than`) after the item's last run
  finished. Before that, once `cache_after` has passed, only the
  `cache_dirs` directories in it are deleted, and nothing when `cache_dirs`
  is unset. Archon's own untracked `.archon/reports/` pages and
  `.archon/swarm-plan.json` at the top of a worktree are disposable and do
  not count as uncommitted work; `.archon/config.toml` and pipelines do.
- The scratch directory of an item that ran without a repository, at the
  same age.
- A snapshot that a read-only stage left behind, as soon as `cache_after`
  has passed, even when it has changes or is locked. A snapshot is
  disposable: normally it is removed when its run ends.

Commits and branches are never deleted. Copy out anything else you want to
keep from a directory that was set aside. The rules in full are in
[`docs/ARCHITECTURE.md` §13.2](ARCHITECTURE.md#132-worktree-gc).

If the disk still fills:

- Run fewer agents at once: lower `[limits] max_parallel_agents` (8 by
  default) or `max_per_repo`, or save an override with
  `archon queue caps --max-parallel-agents 2` (survives daemon restarts).
- Shorten `cache_after`, for example to `"15m"`, so finished items give
  their build directories back sooner.
- Make each build directory smaller. In a Rust project, start with the
  debug information of the dev profile: `debug = "line-tables-only"` or
  `debug = false` under `[profile.dev]` in the project's `Cargo.toml`.

## Select an available model

The default orchestrator uses `claude-code/claude-opus-5-5` at `high` effort.
If you are already signed in to Claude Code or Codex, neither Archon nor Aether needs a separate login for that engine.
After setup, `archon aether models` lists the models your Aether installation
actually exposes: for example `claude-code/claude-opus-5-5`,
`claude-code/claude-sonnet-5-5`, `claude-code/claude-haiku-5-5`,
`claude-code/claude-fable-5-2`, `codex/gpt-6.2-astra`, `codex/gpt-6.1-terra`
and `codex/gpt-6-luna`. The orchestrator's own model is the one model you
set, because it must be known before any agent runs. To use Codex alone,
set `[orchestrator] model` to an available `codex/…` entry before starting
Archon. If you do set `[models] allow`, include the orchestrator's model as
well as every model the stages may use. Archon checks the orchestrator's
model against the allowlist by its canonical id once Aether's catalog
resolves it; a model outside it is refused with a blocker, and no
orchestrator starts.

```toml
[orchestrator]
model = "codex/gpt-6.1-terra"  # any entry from `archon aether models`
effort = "high"
```

Replace `codex/your-available-model` in both examples with an entry from
`archon aether models`, or remove it from the allowlist if you only use Claude.
Account access and the installed engine determine model availability.
Config is loaded when archond starts; restart it after edits when it is safe
to interrupt your work. `archon queue caps` changes saved operator caps without a
restart; these overrides survive daemon restarts until changed or reset.


### Antigravity (Google models)

With Aether 1.4.4 or later and a signed-in `agy` CLI, Aether lists the
`antigravity` provider: `antigravity/gemini-4-hydrogen`, `gemini-4-neon`,
`gemini-4-carbon`, `gemini-4-argon` and `gemini-3.8-flash`. Aether reports no
tier or dollar cost for them, so Archon places them itself: `gemini-3.8-flash`
is `fast`, Carbon and Argon are `balanced`, Neon and Hydrogen are `strong`.
Effort picks agy's `-low` to `-xhigh` variant, clamped by Aether to what
`agy models` lists.

Antigravity is opt-in, because its subscription is small. Archon never picks
one of its models on its own: not for a tier-only choice, a default plan, a
reviewer or worker default, a fallback, or learned routing, even after an item
ran there. It runs one only when:

- a `model_plan` entry names the model; or
- `[models] allow` names the model, which lets tier choices use it, a tier
  entry naming `provider = "antigravity"` included. Among
  equal providers it still comes last, and `provider_weights` gives it at most
  weight 1 unless the table names it.

`[models] deny` refuses it as any other model. Aether reports no quota
headroom for it, so routing keeps its plain weight.

agy also serves other vendors' models, such as `antigravity/claude-opus-5-5`
(`frontier`), `antigravity/claude-sonnet-5-5` (`strong`) and
`antigravity/gpt-oss-120b` (`balanced`). Archon's own picks use these secondary
routes only while Aether lists no tiered model on the vendor's own provider
(`claude-code` or `anthropic` for Claude, `codex` or `openai` for GPT), as on a
machine signed in to Antigravity alone; otherwise the original provider serves
them.

## Saved operator settings

`archon settings [--repo NAME]` shows the stored overlay and each effective
value's source. `--set JSON` replaces that scope's overlay; `--reset` clears it.
For a repository it also shows the saved design preview recipe, which
`--clear-design-recipe` forgets ([design sessions](design-sessions.md#how-the-agent-starts-your-app)).
The same controls are available through verified TUI/GitHub authority and the
orchestrator's `request_authority`; its read-only `settings` tool reads them.
See [operator authority](operator-authority.md) for commands and confirmations.

The order is config.toml, global operator overlay, repository registry and
operator overlay, then the repository file's autonomy limits (only lowering).
Global overlays support autonomy defaults/ceiling, all caps, budget switches,
and a default pipeline. Repository overlays support autonomy defaults/ceiling,
the budget switch, per-item budget, max_per_repo and default pipeline. Other repository caps
and full-auto are refused pending their enforcement implementation. Existing
items retain their saved autonomy; change an item explicitly to update it.

`archon queue caps` now saves its global override across daemon restarts.
`archon settings --reset` clears that overlay, including its other overrides.
