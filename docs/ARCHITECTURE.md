# Archon architecture (v1)

Archon is a hierarchical orchestration layer on top of the
[Aether](https://github.com/mengsig/aether) daemon. The operator talks to one
**orchestrator** agent. The orchestrator plans, queues and delegates work across
many repositories through **pipelines**. The Archon daemon runs those pipelines
by spawning ordinary Aether agents, and it enforces caps, budgets and the model
allowlist.

This document is the design reference: how the components fit together, the
types in `archon-core` they share, and the interfaces between them.

Contents:

1. [Principles](#1-principles)
2. [Components and processes](#2-components-and-processes)
3. [Crate boundaries](#3-crate-boundaries)
4. [Aether integration](#4-aether-integration)
5. [Data flow](#5-data-flow)
6. [State machines](#6-state-machines)
7. [Scheduling, caps and budgets](#7-scheduling-caps-and-budgets)
8. [Pipelines](#8-pipelines)
9. [Configuration](#9-configuration)
10. [The Archon daemon protocol](#10-the-archon-daemon-protocol)
11. [MCP tool surface](#11-mcp-tool-surface)
12. [Operator chat and filtering](#12-operator-chat-and-filtering)
13. [Repositories and worktrees](#13-repositories-and-worktrees)
14. [Lavish plugin](#14-lavish-plugin)
15. [Benchmarks](#15-benchmarks)
16. [Failure modes and recovery](#16-failure-modes-and-recovery)
17. [Aether limitations and how Archon handles them](#17-aether-limitations-and-how-archon-handles-them)
18. [Autonomy](#18-autonomy)
19. [Learning](#19-learning)

---

## 1. Principles

- **Aether is not modified.** Archon speaks Aether's public socket protocol.
  By default it runs its own unmodified `aetherd` with its own config, store
  and socket, and it never writes the operator's Aether configuration (§4.7).
  In shared mode, `archon setup` adds one `[[mcp.servers]]` entry to it.
- **No accuracy loss.** Every worker is an ordinary Aether agent on a native
  harness (`claude-code/*`, `codex/*`, or any Aether provider). Archon never
  runs its own model loop. It only composes prompts, starts agents, and reads
  their results.
- **Quiet by default.** The operator chat shows questions, decisions, blockers,
  outcomes and direct replies. Everything else stays in Aether's TUI and
  `archon log`.
- **The orchestrator decides and the daemon enforces.** The orchestrator
  picks the pipeline and its review level, and the model and effort of the
  stages it has a reason to choose for; the daemon fills the rest with
  defaults. The daemon validates every pick against the model policy, caps
  and budgets, and refuses anything outside them with an error that names
  the allowed values.
- **Durable first.** SQLite is authoritative. Every Aether call that creates
  work carries an idempotency key derived from an Archon id, so a crash at any
  point can be retried without duplicating agents.

## 2. Components and processes

```
 operator ──archon chat──▶ ┌──────────────────────────── archond ─────────────────────────────┐
                           │ socket server (archon protocol, NDJSON)                          │
 aether TUI (full detail)  │ feed (posts' outbox) · dispatcher · pipeline engine · supervisor    │
        ▲                  │ aether link (1 connection, 2 subscriptions) · worktrees · lavish │
        │                  │ SQLite store (archon.db)                                         │
        │                  └───────────────▲──────────────────────────────┬───────────────────┘
        │                    archon protocol│                              │ aether protocol v26
        │                                  │                              ▼
        │          ┌──── archon mcp (stdio) ◀── spawned by ──┐   ┌───────── aetherd ─────────┐
        └──────────┤                                         └───┤ orchestrator agent (root) │
                   │                                             │ run node (root, passive)  │
                   │                                             │   └─ stage agents         │
                   │                                             │        └─ their delegates │
                   └─────────────────────────────────────────────┴───────────────────────────┘
```

| Process | What it is | Lifetime |
| --- | --- | --- |
| `archond` (`archon daemon run`) | The Archon daemon: store, dispatcher, pipeline engine, Aether link, orchestrator supervisor, feed, lavish plugin. | Long-running; one per data directory (§9). Autostarted by the TUI, the chat, and commands and `archon mcp` tool calls that change something; never by one that only reads. |
| `archon` | The CLI, a client of `archond`. With no subcommand it opens the terminal UI (`archon tui`, §4.7); `archon chat` is the line chat over the orchestrator's conversation (§12). | Per command. |
| `archon mcp` | Stdio MCP server. Aether spawns it as the `archon` MCP server, and it proxies each tool call to `archond`. | Owned by `aetherd`. |
| `aetherd` (Archon's own) | In dedicated mode (the default), an unmodified `aether daemon` with its config, store and socket under Archon's directories (§4.7). | Started by any `archon` command that starts `archond`; stopped by `archon daemon stop` (not with `--keep-aether`). |
| orchestrator | One long-lived root Aether agent (`role = "archon-orchestrator"`). Uses native tools plus `mcp__archon__*`. | Created once and supervised by `archond`. |
| run node | One passive root Aether agent per pipeline run (`role = "archon-run:<pipeline>"`), never started. Its children are the run's stage agents, so Aether's tree shows one subtree per item. | Created with the run's first stage agent; cancelled when the run finishes. |
| stage agents | One Aether agent per stage attempt and fan-out slot, a child of its run node. | Created and settled per stage. |

## 3. Crate boundaries

```
archon-core ◀── archon-aether ◀──┐
     ▲  ▲  ◀── archon-queue  ◀───┤
     │  └───── archon-pipeline ◀─┼── archon-daemon ◀── archon (bin)
     │         archon-lavish ◀───┘                       │
     ├──────── archon-client ◀── archon-mcp ◀────────────┤
     │                                                   │
     └──────── archon-bench (bench/) ◀── archon-client, archon-aether
```

| Crate | Owns | Must not |
| --- | --- | --- |
| `archon-core` | Ids (Archon's and Aether's), domain records (repo, queue item, run, stage run, feed), `Config` schema and loading, `ModelPolicy`, the Archon daemon protocol (`protocol`), the `AgentBackend` port trait (`ports`), pipeline catalog vocabulary (`catalog`), and the MCP tool names (`mcp_tools`). | Do I/O beyond reading config files. |
| `archon-aether` | Rust client for Aether protocol v26 (falls back to 25 down to 17): transport, handshake, request multiplexing, subscriptions, typed subset of commands and events (`wire`, `events`), the reconnecting `AetherLink`, and `AetherBackend: AgentBackend`. | Know about queues or pipelines. |
| `archon-queue` | `Store` (SQLite, migrations): repos, items, dependencies, runs, stage runs, feed, questions, spend ledger, pause state, kv cursors, tracked requests. Its read-only readers and `Checkpointer` (§16). Pure scheduler `plan_dispatch`. | Talk to Aether. |
| `archon-pipeline` | Pipeline discovery (built-in, user, repo), TOML parse and validation, prompt templating, and the `RunDriver` state machine (gates, loops, fan-out). | Do I/O except reading pipeline files; spawn anything. |
| `archon-client` | Async client for the Archon daemon socket (`connect`, `connect_or_start`, `request`, `subscribe_feed`), and the NDJSON framing shared with the server. | Contain daemon logic. |
| `archon-mcp` | MCP stdio server (JSON-RPC 2.0): tool schemas, tool-name to `Request` mapping, result rendering. | Hold state; everything goes to `archond`. |
| `archon-lavish` | `Lavish` plugin: detect `lavish-axi`, open/poll/end sessions, parse feedback, degrade when absent. | Talk to Aether or the store. |
| `archon-daemon` | `archond`: socket server, request handlers, dispatcher loop, event pump, orchestrator supervisor, feed builder, worktree manager, engine action executor, orchestrator prompt. | Parse CLI args. |
| `archon` (bin) | clap CLI, `archon chat` renderer, `archon setup` (seeding Archon's own Aether, or MCP registration in shared mode), the dedicated `aetherd` lifecycle (`instance`), `archon daemon`, `archon tui` and `archon aether` subcommands, `archon mcp` entry. | Contain daemon logic. |
| `archon-bench` (`bench/`) | Benchmark runner, arms, graders, report. | Be a dependency of anything. |

## 4. Aether integration

Everything below was checked against Aether's source (`aether-protocol`,
`aether-core`, `clients/protocol.schema.json`, protocol version **26**; Archon
negotiates older versions down to 17, Aether's protocol floor).

The lean creation extension is checked against **v17 + host_context feature**;
protocol 17 and later alone do not imply support.

### 4.1 Transport and framing

- Unix socket: `$AETHER_SOCKET`, else `$XDG_RUNTIME_DIR/aether/aetherd.sock`,
  else `$AETHER_DATA_DIR|~/.local/share/aether/aetherd.sock`. Optional TCP:
  `[aether] address` + `token_env` (the token must have at least 32
  characters). Over TCP the daemon closes idle connections after
  `Welcome.idle_timeout_secs`, so the client pings every `idle/3` seconds.
- Newline-delimited JSON. Frames are capped at 64 MiB.
- Client frame: `{"req": <u64 starting at 1>, "cmd": "<snake_case>", ...fields}`.
- Server frames:
  - `{"frame":"reply","id":N,"result":{"Ok":{"reply":"<kind>","data":...}}}`
    or `{"frame":"reply","id":N,"result":{"Err":{"code":"...","message":"..."}}}`.
    `id: 0` is the daemon explaining why it is about to close the connection.
    Keep it as the disconnect reason.
  - `{"frame":"event","sub":S,"event":Event}`, where `Event = {id, seq, at,
    actor, agent_id?, task_id?, parent_agent_id?, run?, causation?,
    kind:{"type":"task.completed", ...}}`.
  - `{"frame":"delta",...}` is never requested by Archon (`deltas: false`).
- Error codes: `incompatible`, `unauthorized`, `not_found`,
  `invalid_transition`, `invalid_argument`, `unavailable`, `internal`, and
  `history_expired` (with `first_seq`/`last_seq`) for an aetherd whose
  welcome lists that feature; an older one says `not_found` (§4.6).

### 4.2 Handshake

```json
{"req":1,"cmd":"hello","protocol_version":26,"client_name":"archon",
 "client_version":"1.7.0","features":["history_expired"]}
```

The reply is `Welcome {protocol_version, daemon_version, instance_id,
schema_version, pid, features, daemon_protocol_version?, min_protocol_version?,
idle_timeout_secs?, submission_horizon?}`. If Aether refuses the handshake with `incompatible`
and the newest protocol it serves is 25 down to 17, Archon reconnects and
says hello at that one: an aetherd not yet upgraded keeps working, and
images and command notes wait for the protocols that carry them (19 and 23).
No supported Aether serves less than 17, so every connection stores GitHub
watcher allowlists and operator logins. Any other refusal is reported as
"Archon speaks Aether protocol 17..26; the daemon serves {min}..{max}". A change to `instance_id` between connections means
Aether restarted, which triggers reconciliation (§16).

### 4.3 Commands Archon uses

| Purpose | Command | Notes |
| --- | --- | --- |
| Liveness | `ping`, `status` | `status` also feeds `archon doctor`. |
| Model discovery | `list_models` | Checks the allowlist against models Aether can actually run. A listed model that Aether does not know produces a warning, not a refusal. |
| MCP health | `mcp_servers {refresh:false, server:"archon"}`, then `{refresh:true}` when it failed | On every connect and every minute, so Aether reconnects `archon mcp` if it died (§16). `archon status` and `archon doctor` read it too. |
| Create orchestrator | `create_agent` | See §4.4. |
| Create run node | `create_agent {start:false}` | See §4.5. `idempotency_key` = `<run id>:node:<generation>`. |
| Create stage agent | `create_agent` | See §4.5. `idempotency_key` = stage run id; `parent` = the run node. |
| Operator → orchestrator | `send_message {to, content, idempotency_key}` | Key = feed item id. |
| Team roster | `trigger {agent, source:"archon", payload:{note}, idempotency_key}` | Key = `roster:<stage run>:v<version>`; §13.1. |
| Wake orchestrator with Archon news | `trigger {agent, source:"archon", payload, idempotency_key}` | Payload schema in §5.4. |
| Review note to a stage lead | `trigger {agent, source:"archon", payload:{note}, idempotency_key}` | §8.7. A trigger, not `send_message`, so Aether never labels Archon's note an operator instruction. |
| Any other archond text to a stage agent | `trigger {agent, source:"archon", payload:{note}, idempotency_key}` | `AgentBackend::send_note`: hung-call wake, deadline warning, quota report and release (then `resume` while still exhausted), inspection clear (then `resume`), resume and record request (§6.7), clarification assumption, refusal echo, initiative contract, and a steer that is not the operator's note. Only the operator's own words go as `send_message`: chat to the orchestrator, an operator steer note, and a design note's words and answers with its pictures. The note's context goes just before them as Archon's note, under the same key plus `:context`: app details, chain, references, instructions and, on a resume, the agent's and Archon's thread entries. `tests/it/operator_marker.rs` fails on any other call. |
| Answer an `ask_user` | `reply_to_question {to, question_seq, content}` | Used when the question came from Aether's `ask_user`. |
| Read results | `get_task {id}` | `TaskStatus::{Completed{result:{summary,artifacts,structured}}, Failed{error,structured}, Cancelled{reason}}`. |
| Inspect agents | `get_agent {id}`, `list_agents {query}` | Supervisor and reconciliation. |
| Stop work | `cancel {agent, reason}` | Cancels the agent and its live descendants. |
| Revive orchestrator | `wake {agent}`, then `restart {agent}` as fallback | §16. |
| Tune a live agent | `update_agent {id, patch}` | Deadline extension, cost budget top-up. |
| GitHub watcher | `get_github_watcher`, `configure_github_watcher {config, expected_revision}` | Dedicated mode only: the operator's `archon github-watcher` edits, and repointing Archon's `fixed` repositories at the orchestrator (`docs/github-watcher.md`). Every write sends back the `operator_users` it read; only `archon github-watcher operators` changes them. |
| Pause fleet | `pause {agent, subtree}`, `resume` | `archon pause --hard` also pauses running stage agents in Aether. |
| Events | `subscribe {after, query, deltas:false}`, `get_events` | Two subscriptions, §4.6. |

Archon never sends `shutdown`, never edits approvals, never touches memory
or schedules, and never touches the GitHub watcher of an Aether it shares.

### 4.4 The orchestrator agent

```jsonc
{"cmd":"create_agent",
 "role":"archon-orchestrator", "name":"archon",
 "model":{"provider":"claude-code","model":"claude-opus-5-5"},  // [orchestrator].model; must pass ModelPolicy
 "scope":{"workspace_root":"<data>/orchestrator",
          "network":"<status.network_default>",        // see below
          "labels":{"archon":"orchestrator"}},
 "config":{"instructions":"<built-in orchestrator prompt + [orchestrator].instructions_file>",
           "effort":"high",
           "long_lived":true,
           "tools":{"mode":"except","names":["integrate_workspace", "notify"]}},
 "idempotency_key":"archon-orchestrator-<generation>",
 "start":true}
```

- It is a **root** agent. Archon stores its id in `kv.orchestrator_agent`.
  Stage work does not hang under it (§4.5): Aether's `cancel` cascades to
  live descendants, and Archon cancels what a replaced orchestrator left
  running (§16), so replacing the orchestrator would cancel every in-flight
  stage; a child's scope must
  sit inside its parent's, and the orchestrator's holds no worktree; and
  a child may not gate less than its parent, while stage agents gate nothing.
- An explicit `scope` gets `network: denied` unless it says otherwise. Aether
  applies its `[network] default` only to roots created without a scope, so
  Archon reads `status.network_default` and states it (§17).
- No `approval` is sent, so the operator's `[approval] default` applies. The
  orchestrator is attended: the operator can answer its approvals in Aether.
  With `tools = "yolo"` in the global `[autonomy] default`, Archon sends
  `"approval":{"require_for":[]}` instead, from the next generation on
  (`archon orchestrator restart` applies it at once; §18.4).
- It keeps Bash, file tools, web tools and Aether's `ask_user`, `wait_for`,
  `remember`, `send_message`, `list_agents`, `read_task`, `read_artifact` and
  `delegate`. It loses `integrate_workspace` (§18.4), Aether's own `notify`,
  which would bypass Archon's feed, push and notification center (Archon's
  is `mcp__archon__notify`), and `delegate` too while Aether does not name
  the agents that call Archon's tools (§11).
- Its workspace holds `repos/<name>`, a mirror of each registered repository
  (§13.3), and `scratch/` for work in no repository. It reads code in the
  mirrors, which are read-only on disk. Its native tools are not confined
  to the workspace (an Aether limitation, §17).
- `archon-daemon/prompts/orchestrator.md` is the built-in prompt, held to
  12 KiB by a test. It gives the order in which to decide how a request is
  done (answer, read the mirror, delegate, enqueue the cheapest pipeline that
  fits), the review level and model plan of an item, what a helper is given,
  the two operator views, which news wakes it (§5.4) and the GitHub policy.
  What one tool does is said once, in that tool's description (§11), and the
  prompt does not repeat it. Archon appends `## This installation` to it:
  the orchestrator's workspace, where its mirrors and scratch directory are,
  and the user pipelines directory, resolved for this machine.
- Every Archon tool is the orchestrator's, and tests hold that the prompt
  names each one. After the paths Archon appends `## Learned observations`,
  the lessons chosen for this generation of the orchestrator (§19): quoted,
  under their own heading, and said there to be advice that grants nothing.

**What the orchestrator does without an item.** It answers what it knows or
can look up, reads code in a mirror, and delegates what would flood its
context or splits into parts: research on the web or in documents, a wide
read of a subsystem, a comparison, a draft, a second look at a result. A
question about a repository's code is answered in the turn that asks it,
with no item, no worktree and no ship stage. `ask` is still a pipeline, for
a question worth a recorded run and for a repository whose mirror is
withheld (§13.3), but nothing requires it. Every change to a repository is
an item (`enqueue`), so that Archon's worktrees, ship modes, gates, caps and
budgets apply. The prompt says so, and the daemon stands behind it:

- *A helper works in a mirror or in scratch, never in a repository.* Aether
  accepts a child's `workspace_root` only under its parent's, and the
  mirrors are under the orchestrator's, so a helper is given one mirror:
  shared, to read it, or `workspace_mode: "isolated"`, which Aether makes a
  git worktree of that mirror on a branch of the mirror's own, to build or
  try something. Neither reaches the operator's checkout (§13.3). The
  watchdog (§7.4) reads each helper's scope from Aether and cancels one whose
  `workspace_root` or `allowed_paths` lead into a registered repository or
  the worktrees root, resolving symlinks, since Aether compares scope paths
  as written (`Scope::is_narrowing_of`). What stays inside the orchestrator's
  own workspace, its mirrors included, passes. The check covers where a
  helper was placed, not what a native engine's tools can open beyond it
  (§17).
- *No integration.* `integrate_workspace`, which copies an isolated child's
  worktree back, stays hidden: the orchestrator ships nothing, and what a
  helper commits in a mirror stays in the mirror.
- *No edit in a mirror.* A mirror's work tree has no write bit (§13.3), so
  the orchestrator's own edit, patch or shell write into it fails with a
  permission error, on every engine. A change made anyway, after a
  `chmod`, or a commit made through git, is undone at the end of its turn
  and reported in the feed and to the orchestrator.
- *No delegation for an external request.* The prompt forbids `delegate` for
  a GitHub request without operator standing; such a request is answered
  directly, from that repository's mirror when it takes code. Only the
  prompt holds this: the daemon
  cannot tell which request a helper serves. It reads a trigger, and the
  turn that takes it, on the orchestrator's event stream, and a helper's
  creation on the fleet's, which has its own cursor; and one turn may take
  an external request together with an operator message or a helper's
  result. The rule sits in the prompt's
  delegation section, and its `## GitHub requests` section is unchanged, so
  an orchestrator started by an earlier release, which has no `delegate`,
  still passes the GitHub policy check (`has_github_policy`).

**What a delegated child is.** It inherits the orchestrator's `config`:
its tool exposure and approval policy, though not its instructions. Aether
gives a child only the `instructions` its parent passes to `delegate`, or
none, so no rule of the prompt reaches a child by itself: the prompt has
the orchestrator state in each child's `instructions` that it commits and
pushes nothing, stays in the workspace given, overrides no git identity,
asks the operator nothing, and passes the same rules to any agent it
starts. So:

- It sees Archon's MCP tools. `archond` lets a mutating one through only
  for the current orchestrator, by the caller Aether names on the call
  (§11), so a child reads the queue but cannot change it.
- The stage-agent watchdog adopts it (§7.4). A helper is held to the global
  `[models]` policy narrowed by the policy of each repository whose mirror
  its scope reads: one given the mirror of `api` answers to `api`'s policy
  and to no other repository's, and one given `scratch/` to the global
  policy alone. A model or an effort that policy refuses gets the helper
  cancelled, and the orchestrator hears `policy_violation`. Its spend counts
  toward the daily and total budgets.
- It may delegate once more. An agent a third delegation below the
  orchestrator is cancelled for its depth (§7.4), whatever its model. That
  is `[limits] max_delegation_depth = 2`, which the "This installation"
  section of its prompt states.
- It is outside `max_parallel_agents` and `max_stage_agents_per_item`, which
  count stage agents (§7.1). The prompt holds the orchestrator to the
  parallel-agent cap, counting its own children with Aether's `list_agents`,
  and to no children while a budget holds dispatch; the daemon does not
  enforce either.
- Its result reaches the operator through the orchestrator. A turn that
  ends waiting for a child leaves the operator's message open, so the reply
  the orchestrator gives when the child reports is the one `archon chat`
  shows (§12).
- It is the orchestrator's child in Aether, so it ends when the orchestrator
  is replaced. Aether's `cancel` takes an agent's live descendants along. A
  failed orchestrator leaves them running, so when a new agent takes over
  from one, Archon cancels the old agent's subtree, whose results would
  otherwise reach nobody. Each retired generation is recorded before the new
  one starts and swept in the background until Aether confirms, across
  restarts of `archond` and along Aether's own restart chain (§16).

### 4.5 Stage agents and run nodes

Aether's tree mirrors Archon's structure one level down from the
orchestrator: every pipeline run has a **run node**, a passive Aether agent
that its stage agents are children of, and anything a stage agent delegates
sits under that stage agent. The orchestrator stays a separate root (§4.4).
In `archon tui` (Aether's TUI) an item therefore reads as

```
Archon                                  archon-orchestrator
split the parser                        archon-run:refactor
  baseline                                archon-stage:refactor/baseline
  refactor                                archon-stage:refactor/refactor
  verify                                  archon-stage:refactor/verify
  review                                  archon-stage:refactor/review
```

`archon aether agents` passes through to Aether's flat table, which shows
the readable names in its truncated name column; its `--json` output
carries each agent's `parent`.

**The run node** is created the first time a stage of the run is issued:

```jsonc
{"cmd":"create_agent",
 "role":"archon-run:<pipeline>", "name":"<item title, one line, ≤ 40 chars>",
 "model":{"provider":"…","model":"…"},                 // the first stage's model; children state their own
 "scope":{"workspace_root":"<worktree>", "repository":"<repo.name>",
          "network":"<status.network_default, read once for this generation and stored>",
          "labels":{"archon.item":"qi_…","archon.run":"prun_…","archon.pipeline":"<pipeline>"}},
 "approval":{"require_for":[]},
 "config":{"leaf":false, "long_lived":false},          // no instructions, effort, budget or deadline
 "run":"<the run's Aether run id, if one exists already>",
 "idempotency_key":"<pipeline run id>:node:<generation>",
 "start":false}
```

- It has no `objective` and `start: false`, so Aether never gives it a task
  or a turn: it is `created` for its whole life, costs nothing, and is not
  woken by its children settling (Aether notifies a parent only of a child's
  *failure*, and a `created` agent is never scheduled).
- Its scope is the run's worktree (for a team run, the item directory that
  holds the run worktree and every role's worktree, §13.1) and its approval
  gates nothing, so every
  stage agent (same worktree, same repository, the same or a narrower
  network, `require_for: []`) narrows it, which Aether requires of a child.
  The node's network is Aether's `status.network_default` when the
  generation's request is built, stored with it. `[network] default` may
  change while a run is under way (an Aether restart with a new config), so
  each stage agent states the narrower of its node's network and the
  default read when that stage is bound (below): never wider than its
  parent, which Aether would refuse, and never wider than what the operator
  allows now. A node created while the default was `allowed` therefore
  takes `denied` children once the operator tightens it.
- Created without `run`, the node starts the run's Aether run, which its
  stage agents inherit as its children. Archon records that run from the
  node's create reply (`agent.run`) before any stage is bound to the node,
  so the fleet pump knows which Aether run a spawning stage's agent joins
  (§4.6). Later stage agents, and a replacement node, attach to it with
  `run`, so Aether's TUI shows one run per pipeline run.
- Its `config.tools` hides every Archon tool. It never takes a turn, but an
  operator can `restart` a retired (cancelled) node in Aether; the agent
  that results is an ordinary one that cannot act for the orchestrator, and
  it is not Archon's node any more.
- `kv.run_node:<run id>` holds `{agent, generation, request}` while the run
  has a node, and `kv.run_node_agent:<agent id>` names the run of every
  node agent Archon learned of, kept after retirement, so the fleet pump
  skips a node's own events at once (§4.6). The store pruning pass (§16)
  moves an index entry to a minimal `kv.message_run_node:<agent id>` routing
  tombstone once its run finished more than the 7-day retention ago and
  its node was retired. The tombstone is retained for one additional 7-day window so late inbox
  messages still reach the orchestrator, then deleted. Before a new stage agent is bound to it (below) the daemon
  reads it and asks `get_agent` whether the node is still live. A node
  Aether lost (wiped store, cancelled in its TUI) is replaced under the next
  generation's key; the run goes on.
- Aether's idempotency fingerprints the whole `create_agent` frame under
  its key, so a generation's request is decided once: it is persisted
  (`request`, with the model of the stage that needed the node and the
  network default read just before) under the store lock before the first
  `create_agent`, and every retry and every concurrent stage of the run
  sends that stored request. The request stays with the recorded `agent`,
  since later stages narrow its network. A create Aether refuses
  (`invalid_argument`: a record it cannot replay; `not_found`: work it
  created and lost) moves the node to the next generation once; a second
  refusal fails the stage. `unavailable` leaves the request pending and
  re-issues the stage under its key on the next pass.
- **Retirement.** When the run finishes and none of its stage runs is
  live any more, the node is cancelled; its `kv` entry stays until Aether
  confirms that it, every recorded stage agent, and their descendants have
  ended. Aether
  settles a task in the middle of the agent's turn (`complete_task`), and
  the agent completes only when the turn ends, seconds later for an engine
  agent; its cancel cascades through the node's live subtree. So before
  cancelling, the daemon asks `get_agent` for the stage agents that settled
  within the last 60 s, most recently settled first, and waits while one
  is still live, so the last stage ends as `completed` rather than
  `cancelled` and its final turn is not cut short. An agent more than 60 s
  past its own settlement no longer delays cancellation. The usual case
  (the last stage still ending its turn) costs one `get_agent` per sweep.
  After cancellation, all recorded builders are checked, including older
  stages and kept agents: acceptance of a cooperative cancel is not proof
  that it stopped. Unanswered checks retain the node and build cache.
  Retirement is derived from the
  store, not from memory: `stop_run` asks for it at once, and every
  dispatch sweep ranges over `kv.run_node:*` (a primary-key range, so it
  costs what is still to retire, not the store's history) for finished runs
  with no live stage and asks again, so a wait, a cancel that went
  unanswered, an error, or a crash between the run finishing and the cancel
  is repaired on the next pass or after a restart. A generation whose
  create was never answered is replayed under its key first, so a node
  Aether created behind a lost reply is found and cancelled rather than
  leaked.

**Stage agents** are created under the node:

```jsonc
{"cmd":"create_agent",
 "role":"archon-stage:<pipeline>/<stage>",
 "name":"<stage>[ <fan>/<fan_out>][ (attempt <n>[, retry <r>])]",
 "objective":"<rendered stage prompt>",
 "model":{"provider":"…","model":"…"},                 // ModelChoice from the item's ModelPlan
 "scope":{"workspace_root":"<worktree>", "repository":"<repo.name>",
          "network":"<the narrower of the run node's and status.network_default>",  // read and stored when it is bound
          "labels":{"archon.item":"qi_…","archon.run":"prun_…","archon.stage":"<id>",
                    "archon.stage_run":"stg_…","archon.attempt":"<n>","archon.fan":"<0-based slot>"}},
 "parent":"<run node id>",
 "approval":{"require_for":[]},                       // headless: gate nothing
 "config":{"instructions":"<stage contract, §8.6>",
           "effort":"<effort>",
           "leaf":true,                                // false when stage.allow_delegation or tools = yolo
           "long_lived":false,                         // true for the agent kept through a fix loop (§6.7)
           "cost_budget":<remaining item budget, a team slot's share of it (§13.1), or omitted>,
           "deadline":"<the item's deadline, or omitted: a stage has no limit of its own>",
           "tools":{"mode":"except","names":["mcp__archon__enqueue", "…every archon tool…",  // yolo: only the mutating ones
                                             "create_schedule", "update_schedule", "list_schedules",  // §18.4
                                             "notify", "refresh_provider_usage"]}},  // Aether's own
 "run":"<the run's Aether run id (its node's), if known when reserved>",
 "idempotency_key":"<stage run id>",
 "start":true}
```

- **Names are for people.** A stage agent sits under its run node, whose
  row names the item by its title and carries the pipeline and item in its
  role and labels, so the stage agent is named by its stage alone:
  `implement`, `review 2/3`, `implement (attempt 2)`, `ship (retry 2)`.
  The fan slot appears only when the stage fans out, the attempt only from
  the second one, the retry only above one for an infrastructure replacement (§6.3).
  The stage id (valid up to 64) is clipped to 24 characters. Every reserved
  spawn is bound to its run's node before it is sent, so Archon creates no
  stage agent without one; the namer still has the standalone form for an
  agent with no node above it, `#q69g5fav implement · add a greeting`,
  led by the lower-case eight-character ULID suffix used in worktree branch
  names and ended by the title, whitespace-collapsed and clipped to 40
  characters. Nothing
  parses names: the `archon.*` labels and the role carry the exact identity,
  and the store maps agent ids to stage runs.
- The stored `SpawnRequest` (§6.3) is reserved with `parent: pending`. The
  first time the spawn is issued, the daemon reads `status.network_default`,
  resolves the run's node, writes the request back with that parent, the
  narrower of the node's network and that default, and `parent: bound`,
  and only then sends it, so every re-issue under the key repeats the frame
  Aether fingerprints: a default changed after binding never changes a
  replay. A record from before run nodes
  existed has no binding field and is therefore `bound` to no parent and
  no network: it is replayed exactly as stored, with
  `status.network_default` at send time as that daemon sent it, and the
  root agent Aether may already hold for it is found rather than refused.
  A `pending` spawn of a finished run is settled `cancelled` without
  reaching Aether: nothing was ever sent for it.
- A stage re-issued under its key after its bound node was lost is refused
  by Aether (a dead parent) and fails; the driver treats that like any
  failed stage. This needs the node to vanish between binding and a
  successful create, and the failure is visible, so the daemon does not
  special-case it.
- The reply is `Reply::Agent(Agent)`. Archon persists `agent.id`,
  `agent.current_task` (the task created from `objective`) and the Aether run
  id (from the `agent.created` event or `get_task.run`).
- Stage agents are headless, so `approval` gates nothing. Under the
  operator's `approval = "ask"` a gated tool call would otherwise wait for
  nobody until the hang guard stopped it.
- Isolation: Archon creates its own git worktree (§13) and passes it as
  `workspace_root`. Aether's isolated-worktree mode exists only in the
  agent-side `delegate` tool, not in `create_agent`.

### 4.6 Event subscriptions

`archond` holds **one** Aether connection with two subscriptions. It persists
a cursor per subscription in `kv` after handling each event. Delivery is
at-least-once, so every handler is idempotent.

| Subscription | Query | Handles |
| --- | --- | --- |
| `orchestrator` | `{agent: <orchestrator>, types:["agent.message","agent.turn_completed","custom","agent.started","question.asked","agent.failed","agent.cancelled","agent.completed","agent.restarted","agent.usage_updated","inbox.delivered","inbox.consumed","compaction.completed","compaction.native"]}` | Waking conversation reads (§12), questions, supervisor, adopting an Aether restart (§16), orchestrator spend, restating the directives after a compaction (§18.5). |
| `fleet` | `{types:["agent.created","agent.started","task.completed","task.failed","task.cancelled","agent.failed","agent.cancelled","agent.completed","agent.turn_completed","agent.waiting","agent.message","agent.usage_updated","tool.requested","tool.started","tool.retried","tool.succeeded","tool.failed","tool.cancelled","tool.denied","tool.replayed","question.asked","inbox.delivered","inbox.consumed"]}` | Stage progress (§6.3), including tool events from descendants and nonblank assistant messages. Also handles stage completion, spend, questions, model policy, run-node inbox forwarding, authenticated relay provenance and unread-inbox health. A kept agent resumed for a fix answers with `agent.turn_completed` (§6.7); a lead whose `agent.waiting` is on its inbox alone may be parked with its task open (§6.7). A child's `agent.completed` also counts its lead's review (§8.2, review notes). An agent's end (`agent.completed`, `agent.failed`, `agent.cancelled`) also wakes the dispatcher, which stops what a settled stage agent delegated (§6.3). |

When Aether records `turn_ended_after_tool_error` for the current orchestrator,
Archon sends one keyed trigger with the failed tool and error. A second
consecutive failing turn posts a blocker to the operator. A gap in failing
turns or a different orchestrator starts a fresh chain.

The `fleet` subscription also forwards message inbox entries addressed to
run nodes (§5.5). It also keeps, per agent that works for an item, the
inbox items delivered and not yet consumed (`kv.inbox_unread_<agent>`,
cleared by `inbox.consumed` and by the agent's end). An agent of a running
stage, the stage agent or one beneath it, that leaves an item unread past
`[dispatcher] inbox_unread_after` (15 minutes by default) is a stage health
warning (`stage_warnings`) in `get_item` and `status`: a lead that died while
the agents it delegated to finished looks like this. `agent.created` events whose `parent_agent_id` is
a known Archon agent (the orchestrator, a stage agent or a watched child) are
checked against `ModelPolicy`, and an offending agent is cancelled (§7.4).
The event's `kind` carries the model and effort Aether admitted. A stage
agent's own `agent.created` names its run node as parent; Archon checked
that model when it spawned the stage, so the watchdog only records the agent
as its run's item's (`kv.link_stage_agent_<agent>`, pruned with the item, §16). Aether emits that event
before any of the stage's own children exist, so a child delegated before
the spawn reply is recorded still has a known parent, and so do its
children at every depth.

A watched child is owned before it is checked: `kv.link_child_<agent>`
attributes its spend to the item, and `kv.link_unchecked_<agent>` marks the
verdict pending until the check ends, so an event retried after a lost
connection is checked again. A child Aether no longer knows is checked by
model alone. An effort Archon cannot parse is refused when `max_effort` is
set, since it cannot be compared with the cap.

A settling event (`task.*`, `agent.failed`, `agent.cancelled`) can arrive
before the spawn reply that tells Archon the agent is a stage's. The stream
is handled in order, so such an event waits (up to 5 s) only when it could
be one. The wait is not a poll: the executor signals each spawn whose
outcome it recorded (`DaemonContext::spawn_recorded`) and the waiting event
looks again at once, with one more look a second as a net for a stage that
stops spawning any other way. An event could be a spawning stage's when its
agent is neither a stage agent, a run node
(`kv.run_node_agent`, which covers every retired node's `agent.cancelled`
for the 7-day retention of §16)
nor a watched child, and some `spawning` stage whose request may have
reached Aether (`bound`) joins the event's Aether `run`, or that run is not
known. Every other event is handled at once, so one run's spawn never
delays another's settles, spend or watchdog checks. An event the wait
misses is still settled: the executor asks `get_task` right after recording
a new stage agent.

On (re)connect Archon subscribes with `after = cursor`. If a cursor is missing
(first start), it subscribes with `after = None` (live only) and reconciles
from `get_task` (§16). A cursor that does not parse is treated the same way,
with a warning, rather than replaying from event 0.

Aether's history retention may delete events a cursor has not reached. Before
subscribing, each stream reads one page (`get_events`, Aether's 500-event
replay page) after its cursor. A refusal naming expired seqs `first..=last`
(the `history_expired` code when the welcome lists the feature, else the
`not_found` text "event history expired within sequence range a..=b") makes
the stream save `last` as its cursor, reconcile (§16) and post one feed
system note naming the span it skipped, then subscribe after it. A replay
that still hits the gap (history expired after the check) is hung up on by
Aether; the next connect finds it the same way.

An event whose handling fails with a local I/O, protocol or Aether error is
tried up to 3 times, 1 s and then 2 s apart, before it is reported in the
feed and skipped. An unanswered Aether instead ends the stream's pass, and
the event is handled again after the reconnect.

### 4.7 Archon's own Aether, and the `archon` MCP server

Aether reads its `[[mcp.servers]]` only at daemon start, and every agent of
a daemon sees every server's tools. If Archon registered its server in the
operator's own Aether, every plain Aether agent would see Archon's tools,
and registering would mean restarting the operator's daemon. So by default
Archon runs its **own** Aether instance: `[aether] mode = "dedicated"`.

| Variable | Dedicated instance |
| --- | --- |
| `AETHER_CONFIG_DIR` | `<archon config>/aether` (`~/.config/archon/aether`) |
| `AETHER_DATA_DIR` | `<archon data>/aether` (`~/.local/share/archon/aether`) |
| `AETHER_SOCKET` | `aetherd.sock` beside archond's socket: `$XDG_RUNTIME_DIR/archon/aetherd.sock`, else `<archon data>/aetherd.sock`. Moving archond's socket with `ARCHON_SOCKET` moves this one too, so two Archon setups never share an instance. |

Every `aether` process of the instance gets these three variables, plus
`ARCHON_CONFIG_DIR`, `ARCHON_DATA_DIR` and `ARCHON_SOCKET`, so the
`archon mcp` it spawns reaches the right `archond`. The operator's own
`aetherd` is never started, stopped or contacted in dedicated mode.

**Setup.** `archon setup` creates the instance's config directory (mode
0700) and never writes to the operator's `$AETHER_CONFIG_DIR|~/.config/aether`.

| File | Treatment | Why |
| --- | --- | --- |
| `config.toml` | Copied from the operator's, then changed: `[listen]` and `[serve]` are dropped, any `archon` MCP server is dropped, and Archon's server is added. It is parsed and validated before an atomic write; a config that does not parse is refused and nothing is written. | It must differ (the MCP server). `[listen]` would fight over the operator's TCP port, and `[serve]` webhooks address the operator's agents. Engines, models, routing, network, approval and scheduler settings carry over. So does a `[remote]` section, in Aether builds that have one: that listener is off until it is enabled on the instance, which then needs an address of its own ([guide](guide.md#using-archon-from-aethers-remote-app)). |
| `providers.toml` | Symlink. | Aether only reads it, so both instances share one set of provider settings. |
| `ui.toml`, `themes/`, `voice/` | Symlinks. | TUI preferences, optional custom themes and installed voice backends. The TUI saves `ui.toml` by rename, so a change made in `archon tui` replaces the link with the instance's own copy, which is harmless. Aether's `/voice setup` resolves the instance directory and creates each install in a new directory under `voice/`, through the link, so both instances use the same installs. |
| `voice.toml` | Copied once, as the instance's own regular file (mode 0600, staged in a private temporary directory beside it and published without replacing anything). Never a link. | Aether's `/voice setup` refuses a `voice.toml` that is a link or a directory before it writes anything. The copy is correct because the file holds absolute paths. A later change to the operator's file does not reach the instance, and `/voice setup` in `archon tui` writes the instance's file, not the operator's. |
| `credentials.json` | **Not shared.** | Aether writes it by atomic rename, locked by a `credentials.json.lock` beside it, and it refuses a symlinked lock. A symlink would fork on the first token refresh, and with rotating refresh tokens one side would be logged out. The `claude-code` and `codex` engines use their CLIs' own login, which both instances share already. For a stored Aether login, run `archon aether login <provider>`. `archon doctor` warns when the operator has credentials that the instance lacks. |
| lock files, backups | Ignored. | They belong to the operator's instance. |

`archon setup` is idempotent. When the instance's config exists, it only
appends the `archon` server if that is missing (the same parse-validate-append
as shared mode) and repairs the links. It never replaces a real file with a
link. `archon setup --resync` re-seeds `config.toml` from the operator's
current config and keeps the instance's existing `archon` server entry. The
seeded file starts with a comment that names its source.

**`voice.toml`.** Earlier versions linked the instance's `voice.toml` to the
operator's, and `/voice setup` in `archon tui` then failed with "voice.toml
must be a regular file, not a link or directory". `archon setup` (with or
without `--resync`) and every `archon tui` start heal this: a link to the
operator's file is replaced by a copy of its bytes, and a dangling link is
removed so `/voice setup` can create the file. An instance `voice.toml` that
is already a regular file is never replaced, also not by `--resync`: it may
hold the result of this instance's own `/voice setup`. A link to any other
file, or a directory at that path, is left alone and reported with the path
and the fix, by `archon setup`, `archon doctor` and (on stderr) `archon tui`,
which still starts. Only `archon setup` copies the operator's file where the
instance has none; `archon tui` never creates one. To take the operator's
file again, delete the instance's `voice.toml` and run `archon setup`.

No step replaces something it did not inspect. A change is made only while
holding Aether's own `.voice-setup.lock` in the instance directory, which its
installers hold from before they read `voice.toml` until they have saved it;
while a `/voice setup` runs, nothing is changed and this is reported. Under
the lock the path is inspected again, a link is moved aside in one step and
put back if it is no longer the link that was inspected, and the copy is
published by hard link, which fails where a file already exists. A file that
appears at any point, from an editor or another process, therefore wins.

**Lifecycle.** Every command that needs `archond` (`chat`, `say`, `status`,
`daemon start`, …) first makes sure the instance answers on its socket. If
it does not, the command takes `<archon data>/aetherd-start.lock` (an
advisory `flock`), checks again, and runs `aether daemon` with the instance
environment in the instance's data directory. That command returns once
the detached daemon listens. `archond` itself never starts Aether. In
dedicated mode it connects only to the instance's socket, and config
validation refuses `[aether] socket` or `address`.

- `archon daemon stop` stops `archond`, then in dedicated mode runs `aether
  stop` against the instance. `--keep-aether` stops only `archond`;
  `--aether` (alias `--all`) is refused in shared mode.
- `archon daemon status` shows both daemons.
- `archon tui` connects/starts archond and the selected Aether instance, then
  sends operator-only `OrchestratorAttach`. The supervisor ensures a live
  orchestrator under its lifecycle lock and returns a strict snapshot in
  `Reply::Orchestrator`; unavailable links, backoff and standby are errors.
  The CLI retries transient unavailability within a five-second startup
  window, drops its client, and execs `aether tui --agent <resolved-id>`.
  Native `--theme`, `--ascii`, `--reduced-motion` and `--plain` options are
  forwarded unchanged. In dedicated mode it also writes the operator
  commands (`archon_core::operator_commands`: `/answer`, `/approve`, …) to
  `tui-host-commands.json` in the data directory and passes
  `--host-commands <file>` (`"host": "archon"`), so they join the TUI's
  slash menu and are sent as ordinary messages for archond to apply.
  archond answers the read commands (`/status`, `/queue`, `/item`,
  `/questions`, `/repos`, `/lessons`) in a note in the TUI at once, with no
  orchestrator turn; without notes the orchestrator is told the answer.
  The file also carries an optional `welcome` block (title `Archon`, up to
  eight lines: repositories, queue counts, an example request, the `/` hint)
  built from archond's status at launch; when archond does not answer within
  one second the block is a plain fallback line. Older Aether ignores it.
  `/pause` and `/resume` are Aether built-ins and stay `archon chat` commands. An Aether whose
  `tui --help` lists no `--host-commands` gets a warning and no host
  commands. There is no additional renderer or refresh loop.
  Aether can fall back if the selected agent disappears after exec; exit and
  rerun to reattach.
- A bare `archon` does what `archon tui` does with default options. Where the
  TUI cannot run it opens `archon chat` (§12) instead, with one line on
  stderr saying why: stdin or stdout is not a terminal, or `[aether] address`
  (TCP) is set. `cmd::bare::front` decides from those two facts alone. Any
  other failure to open the TUI is an error that names `archon chat` and
  `archon doctor`, never a fallback. Nothing can be added to Aether's own
  words after the exec, so a bare `archon` first asks `aether tui --help` and
  refuses an Aether that lacks an option it passes; `archon tui` asks only
  to offer `--host-commands`, and hands over whatever the answer. `--json` is refused before either opens.
- `archon aether <args…>` runs any `aether` command against the instance,
  for example `archon aether agents`. It refuses to run before
  `archon setup`, because Aether would otherwise write default templates
  into the empty directory.

Because the instance's config always declares the server before its daemon
first starts, a new install never needs a restart.

**Keeping the registration current.** An upgrade can need something of the
registration that an older `archon setup` did not write; today that is
`send_caller_meta = true` (§11). The instance's config is Archon's own file,
so Archon repairs it without the operator, on every path an upgrade takes
(the installer, `archon update`, a source install): the repair is part of
the start check every command runs, not of a migration step.

- The check also asks whether the `archon` server entry lacks what this
  binary needs. If so the command takes the start lock, writes
  `<archon data>/aetherd-reload-owed`, and rewrites the entry in place
  (`migrate_archon_server`: the field is set and missing tool classes are
  added; the entry's other settings and every other section are kept, the
  file's leading comment block too; other comments are lost, in a file
  Archon generated). The result is parsed and checked before an atomic
  write. A config that does not parse is left alone and reported by `archon
  doctor`.
- Aether reads MCP settings only as it starts, so an `aetherd` that already
  answers still has the old registration. While the marker exists, a
  listening `aetherd` is stopped (`aether stop`, waiting up to 15 s for the
  socket to go quiet) and started again; the marker is removed once no
  `aetherd` runs with the old registration. The marker is written before
  the file changes, so a crash in between costs one restart too many, never
  one too few. `archon setup` and `archon setup --resync` do the same.
- An `aetherd` that has just stopped answering may hold its store a moment
  longer, and the `aether daemon` that follows then exits with `another
  aether daemon is already running`. On that one error the start is retried
  every 250 ms for up to 15 s; any other failure is returned at once. This
  also covers `archon daemon stop` followed directly by a command
  that starts it again.

Not covered: a config that was brought up to date by hand or by an older
binary's `--resync` while `aetherd` kept running leaves no marker, so
nothing tells Archon the daemon is stale. `archond` notices the unnamed
calls (§11) and its notice names the restart: `archon daemon stop`,
after which `archon daemon start`, or any command that starts archond,
starts it again.

**Shared mode.** `[aether] mode = "shared"` keeps the earlier behaviour.
Archon uses the operator's `aetherd` (`[aether] socket`/`address`, else
Aether's own resolution, §4.1). `archon setup` appends a server registration to
the operator's `$AETHER_CONFIG_DIR|~/.config/aether/config.toml` if no server
named `archon` exists yet, then asks the operator to restart `aetherd`. The
bench's private `archond` uses shared mode, pointed at the Aether under test.
Shared mode refuses the operator's `/answer` chat command (§5.2).

`archon setup` writes caller metadata and the tool classes from Archon's
tool registry. Aether can replay a dropped call to a tool marked `read_only`.

```toml
[[mcp.servers]]
name = "archon"
command = "/abs/path/to/archon"
args = ["mcp"]
send_caller_meta = true

[mcp.servers.classes]
list_pipelines = "read_only"
list_repos = "read_only"
model_policy = "read_only"
list_queue = "read_only"
get_item = "read_only"
get_stage = "read_only"
queue_status = "read_only"
cost_report = "read_only"
model_evidence = "read_only"
autonomy_policy = "read_only"
list_artifacts = "read_only"
read_artifact = "read_only"
guide = "read_only"
settings = "read_only"
request_status = "read_only"
register_repo = "mutation"
enqueue = "mutation"
update_item = "mutation"
cancel_item = "mutation"
retry_item = "mutation"
pause = "mutation"
resume = "mutation"
notify = "mutation"
ask_operator = "mutation"
record_chat_answer = "mutation"
withdraw_question = "mutation"
publish_report = "mutation"
set_directive = "mutation"
clear_directive = "mutation"
message_orchestrator = "mutation"
enqueue_initiative = "mutation"
update_initiative = "mutation"
steer_item = "mutation"
record_lesson = "mutation"
refresh_item = "mutation"
publish_artifact = "mutation"
submit_verdict = "mutation"
request_merge = "mutation"
promote = "mutation"
request_authority = "mutation"
clear_notifications = "mutation"
approve_intent = "mutation"
watch_repo = "mutation"
github_reply = "external"
```

Within one daemon, MCP servers are global, so every agent of the daemon that
runs `archon mcp` can see `mcp__archon__*`. In dedicated mode those agents are all Archon's. Archon
narrows this in three ways:

1. Stage agents get `tools: except [mcp__archon__…]`: every Archon tool, or
   only the mutating ones for an item with `tools = yolo` (§18.4).
2. Tool calls are treated as orchestrator calls, except `message_orchestrator`,
   which requires stage-agent caller metadata (§5.5), and the stage's own
   `publish_artifact` and `submit_verdict` (§8.6), which act only on the
   calling stage run. `archond` lets a
   mutating tool through only for the current orchestrator, by the caller
   Aether names (§11).
3. Operator-only actions (raising an autonomy ceiling, caps, repo removal,
   chat messages, answers to questions, hard pause) are not exposed over MCP
   at all.

In shared mode, a non-Archon Aether agent can read with these tools. Through
a registration without `send_caller_meta`, which cannot tell callers apart,
it can change Archon only while the orchestrator in charge cannot delegate
(§11, §17).

On the `claude-code` engine Aether serves its harness tools and every MCP
server's tools through one `aether` MCP bridge, so claude names Archon's tools
`mcp__aether__mcp__archon__<tool>`. `ToolExposure` uses Aether's names
(`mcp__archon__<tool>`) and filters the bridge. Live runs confirmed that the
orchestrator sees all of Archon's tools. Guarded stages now expose only
`message_orchestrator`; yolo stages also expose the read-only tools.

## 5. Data flow

### 5.1 Operator request to shipped PR

1. The operator types in `archon chat`. The CLI sends `Say {text}`. `archond`
   appends `FeedEntry::Operator` and calls Aether `send_message(orchestrator)`.
   Its `inbox.delivered` event makes the chat await the reply (§12).
2. The orchestrator reads the catalog (`list_pipelines`, `model_policy`,
   `list_repos`, `autonomy_policy`), plans, and calls `enqueue` once per unit
   of work with the autonomy knobs it chose (§18.1) and, for the stages
   whose model it has a reason to choose, a `model_plan` entry with an
   optional `model_reasons` line. Archon fills the stages left out (§7.4).
   It replies to the operator in its final turn text, which
   becomes `FeedEntry::Orchestrator`.
3. The dispatcher (§7) selects the item and moves it to `Dispatching`. It
   creates the worktree and branch, creates a `PipelineRun`, and asks the
   `RunDriver` for its first actions.
4. For each `EngineAction::Spawn`, the daemon checks agent capacity, persists a
   `StageRun{Spawning}`, calls `AgentBackend::spawn`, then persists the Aether
   ids and marks the stage run `Running`.
5. A `task.completed`, `task.failed` or `task.cancelled` event for a stage
   task makes the daemon read the outcome with `get_task`, persist it with its
   `Verdict`, and feed it to `RunDriver::on_stage_finished`. The driver returns
   the next actions: spawn the next stage, loop back with feedback, wait for
   the operator at a gate (§18.3), have archond deliver the change (§8.7),
   or finish.
6. When the run finishes, the item reaches a terminal state. The daemon
   appends a feed `Blocker` when operator action is needed, otherwise an `Outcome`, triggers the orchestrator with `item_finished`,
   and releases capacity so the dispatcher runs again. The orchestrator may
   follow up (enqueue a fix, notify a decision). It no longer needs to post the
   outcome itself, because the daemon already did. The notification text is
   clipped at 2000 characters and the `item_finished` summary at 4000; a
   clipped summary says so. A succeeded or failed item's also names
   `get_stage` with its run, which reads every stage's output in full (§11);
   a cancelled item's is its cancel reason, so it names nothing. A compacted batch keeps at most ten events besides
   pinned ones (§5.4), so its summaries stay near 40,000 characters.
   A failed or cancelled item's summary ends with a line, kept past that
   clip, giving its failure class, read from its failing stage's record:
   *structural* (a failed verdict or check, the review cap, a timeout, a
   missing workspace), *environmental* (quota, an engine crash, the catalog)
   or *external* (a cancel, an operator blocker), and a suggested next
   attempt naming the model and effort that ran: the same, one effort step
   up, or a stronger model. It is advice only: archond never raises an
   effort or changes a model after a failure, and a retry without a
   `model_plan` runs the stored plan; the orchestrator chooses (A12).

### 5.2 Questions

- `ask_operator` (MCP) does not block. `archond` records a `Question` and a
  feed entry, with the caller Aether vouched for as its `asked_by` when the
  call carried caller metadata. When the operator answers (`archon answer <q> <text>` or
  `/answer` in chat), `archond` triggers the orchestrator with
  `operator_answer`.
- The store gives every `Question` a permanent `number` as it records it
  (store migration 4 numbered the existing ones in asking order). Numbers are
  never reused, so `Q7` names the same question in `archon questions`,
  `archon answer 7` and the chat's `/answer 7`, and a number whose question has
  closed is refused instead of resolving to another one.
- Aether `ask_user` blocks. `archond` sees `question.asked` for the
  orchestrator or a stage agent and records a `Question` with
  `aether_question = {agent, seq}`. The operator's answer goes back through
  `reply_to_question`.
- An operator gate (§18.3) asks a `Question` too. `archond` decides the gate
  from the answer itself and does not trigger the orchestrator.
- So does a merge confirmation (§18.6). `archond` merges or declines from
  the answer itself, and the orchestrator hears `merge_finished`, not
  `operator_answer`. An answer that is not one of its options is refused,
  and the question stays open.

An answer is delivered first and recorded after. `archond` closes the
question and echoes the answer to the feed only once the reply, the gate
decision, the reopen or the `operator_answer` trigger has gone through. If
delivery fails (for example, Aether is unreachable), the operator gets the
error and the question stays open, so answering again retries it. Answers
are handled one at a time, so each question is delivered once.

A "Reopen it?" answer (§14) is the exception: it is recorded first, in the
same step under the store lock that checks its report still asks it, and
the page is reopened after. A withdrawal of that question checks the same
thing in the same way, so exactly one of them closes it. A losing
withdrawal does nothing. A losing answer is refused with the reason (for
example, that its report's gate closed), and nothing reaches the
orchestrator.

**Answers from the orchestrator's Aether chat.** The operator can be in the
orchestrator's chat with neither the `archon` CLI nor the localhost Lavish
page at hand (Aether's remote app is that case), so `archond` takes an
answer from there too. There is one answer path, `handlers::answer_question`;
`archon answer` and the chat command both end in it and differ only in the
`AnswerVia` recorded on the `Answer` feed entry (§12).

- The orchestrator pump (§4.6) already classifies each `inbox.delivered` on
  the orchestrator's stream for reply detection (§12):
  `from_operator = kind == "message" && actor == "user"`. The chat command
  reuses that one check. When it holds and the message's whole text, trimmed,
  is `/answer <number, Q<number> or q_… id> <answer>`, `archond` applies it.
  An agent's message (`actor = agent`), a relay or any other Archon news, and
  a GitHub request (all `external_trigger` items) never match, and a
  `/answer` embedded or quoted in a longer message is not the whole text.
- The orchestrator still receives the message. Its instructions say that the
  daemon applied it: it acknowledges in one line and neither answers the
  question again nor treats the text as a request.
- The outcome is never silent. `archond` pushes a `chat_answer` event (§5.4)
  saying what was applied, or why not: a malformed command, an unknown
  number, a closed question, or a refusal of the answer path. The
  orchestrator restates it in the same chat. A refusal is also a `System`
  feed entry. Only a store failure is returned to the pump (§16).
- The command is applied at most once: the pump marks the event seen before
  applying it, as it does for reply detection, so a replay cannot answer
  twice. A crash between the two drops the command; the question stays open.
- **Dedicated mode only.** In Aether, a connection that authenticates with
  the `[listen]` token is recorded as the same `user` actor as the operator
  at the Unix socket (`aether-daemon` `authz`: `AuthContext::Token` becomes
  `Actor::connected_user`); only a paired device with the observer role is
  a different actor (`client`). Archon's own instance has no `[listen]`
  (§4.7), so there `user` is the Unix socket, which the same OS user as
  `archond`'s own socket guards, or a device the operator paired with the
  operator role. In `mode = "shared"` the token would widen who can pass a
  gate, so the command is refused there with that reason, and `gate_opened`
  names `archon answer` instead. No setting changes this.
- A whole-message `/merge <item> [--ignore-checks]` is taken the same way,
  by `chat_merge`, also in dedicated mode only and at most once. It merges
  through the path `archon merge` uses (§18.6). A refusal before any merge
  began is a `System` entry and a `chat_merge_refused` event; a merge that
  began ends in `merge_finished`.

`record_chat_answer` (MCP, the orchestrator only) closes a question the
orchestrator asked with `ask_operator` once the operator's plain chat reply
answered it, with the operator's words and `AnswerVia::ChatReply`. Nothing is
routed and no `operator_answer` follows, since the orchestrator read the
reply itself. The caller must be the current orchestrator, by Aether's
out-of-band caller identity (§5.5), and must be the agent that asked:
`ask_operator` stores that same caller identity on the `Question`
(`asked_by`), and the two ids have to match. A question another agent asked,
one an earlier orchestrator generation asked, and one with no recorded asker
(asked without caller metadata, or stored before `asked_by` existed) are
`forbidden`; unknown ownership never authorises closing. So is a question
anyone else waits on: an Aether `ask_user` question, an operator gate's
question, a report's "Reopen it?" question, and a merge confirmation, the
cases the answer path routes elsewhere. The orchestrator therefore has no way to answer a
gate, and the operator's `/answer` or `archon answer` closes what it cannot.

**Questions that close without an answer.** An open question is one that still
needs the operator. Startup and every coordination pass (at most five minutes
apart) close the others with `withdrawn: <reason>`, `AnswerVia::Archon` and a
feed entry, so every surface that lists or counts open questions drops them
and history keeps why. Closing never applies, merges or grants anything.

| Question | Closes when |
|---|---|
| Operator gate | its gate is decided or withdrawn |
| Report's "Reopen it?" | no gate waits on the report |
| Merge confirmation (§18.6) | the pull request is merged or closed, on GitHub or anywhere else; its head moved; the item is no longer `succeeded` with that delivery; a local branch is gone, moved or already in its base |
| Authority confirmation (§18.7) | the change is already in force; a "yes" would be refused (the state, channel or subject changed, or the action no longer fits it); it was applied, declined or interrupted but left open. The operator is told when it was interrupted or can no longer be applied |
| Aether `ask_user` | the asking agent has ended. The current orchestrator's stay, as it is revived when it fails |
| Deviation approval | its stage has ended |
| Other question about an item | the item was cancelled after it was asked (requeued or not), or no longer exists. A finished item's stays: the orchestrator can still act on the answer |

Reconciliation uses the apply paths' read-only checks. It can read back settings
and caps, repository settings and commit identity, repository removal, resumes
with no agents to release, directive clearing, watcher configuration, completed
correction undos and unchanged autonomy on a succeeded item. Other autonomy
edits can record a grant, a lesson edit still confirms its lesson, and a
correction or memory retry may record or deliver feedback. These actions stay open while their effects
are uncertain and the checked preconditions still hold. A source that cannot be
read (GitHub, Aether, a broken repository file) leaves its question open when
the available checks cannot settle it. An action that fails after answering
"yes" closes on the next pass as interrupted. `withdraw_question` (MCP, the
orchestrator only) closes a question asked with `ask_operator` by this orchestrator, or one
it replaced that Archon still records, with the orchestrator's reason. It refuses
confirmations, gates, `ask_user` and "Reopen it?" questions and other agents'
or unrecorded askers', so it answers nothing. A "no" (or `/reject <n>`) closes a
confirmation however stale it is.

### 5.3 Spend

`agent.usage_updated` carries **absolute** totals per agent. The ledger stores
one `(agent, cost_usd, cost_basis, estimated_cost_usd, tokens)` row per agent
with what has been charged for it, and splits each charge into the local days
in which it grew. Aether prices a turn at list price while it streams and
replaces that with the provider's figure when the turn ends, so a total may
come down. A *settled* total (`cost_basis = provider_reported` with
`cost_complete = true`) is the agent's charge, and all of it is billed. It
never goes below the highest settled total before it (`spend.settled_cost_usd`,
schema V9), so reporting less cannot evade a budget. What it takes back comes
out of that agent's own days, newest first, so no day is credited with what
another agent spent in it. Any other lower total keeps the cost already
charged and is logged as a warning; the estimate is never settled and only
grows. `GetItem` reports each
stage's cost from its agent's ledger row plus the rows of the agents it
delegated to, and derives each run's `cost_usd`
from that run's stages and delegated descendants on every read, including terminal runs. Late usage
therefore remains with its own stage and run across retries and restarts.
A kept agent passing to a later attempt records what it and the agents
beneath it had been charged (kv `agent-handoff/<agent>/<attempt>`), and
each attempt is charged only what was spent between its hand-off and the
next, so an item's attempts add up to what its agents cost.
A stage that delegated also reports the split (`delegations` in `GetItem`,
`delegation` in `GetStage`): its own agent's cost, the delegated agents'
cost, and each delegated agent with its parent, model, effort and cost. Its
text in `get_item` and `get_stage` counts the agents by effort
(`… for 3 delegated agent(s) at effort 2 medium, 1 x_high`), so the mix shows
at a glance.
Schema V8 (`delegated_agents`) records who delegated to whom as the watcher
links each child, and the child's effort, read from Aether's agent record
as it is linked and again when the stage's owed stop is confirmed (§6.3);
the effort reads as unknown only while neither read has answered. A run's and an
item's totals sum each agent once, so the split adds nothing to them. Model
evidence compares the same complete stage cost.
The persisted finish-time run cost is retained for compatibility, but is not
authoritative for item detail. Delegated children count toward item/global
budgets and their own run totals, but have no stage rows. Schema V6 records
agent-to-run ownership before children spend, including descendants created
before the stage spawn reply. This ledger ownership outlives watcher pruning.
Legacy agents are backfilled only where the item has exactly one run; old
child spend on an item with multiple runs has no recoverable run attribution
and remains in the item/global totals.
With `limits.count_estimated_cost = true` (the default), separate API-equivalent
estimates count toward budgets. A budgeted stage gets an Aether hard
`cost_budget` only when `list_models` pricing and the `providers` protocol prove that Aether
reports dollar cost: Claude Code reports it, Codex does not, and an HTTP
model needs pricing. Provider names may be customized. Protocols v14 to v17
expose no explicit `reports_cost` flag; missing model/provider metadata or
an unknown engine conservatively omits the hard cap and requires estimates.
How Archon decides whether those dollars are billed (the stored request's
`cost_billing`):
- An HTTP provider (`engine: false`) with model pricing is `billed`.
- A Claude Code provider is `subscription` when Aether's `providers` reply
  shows a `five_hour` or `seven_day` usage window that is fresh (not
  `stale`), and every such window has headroom left. Claude Code reports
  those windows only for a subscription login, never for an API key. Aether
  caches them by provider, so after a switch to an API key they go stale
  (`usage_stale_after`, 15 min by default). An exhausted subscription, the
  likeliest one to be switched, counts as `unknown`.
  Such a stage gets no Aether hard cap, since its list-price dollars are
  notional. Its interim usage is not refused as unaccounted, because Claude
  Code completes its cost at turn end. Its dollars are still recorded, shown
  and counted by the ledger checks below.
- A Claude Code provider without those windows is `unknown` and keeps the
  hard cap. A stop on that cap adds "(notional cost: …)" to its error,
  because the dollars may not have been billed.
- Codex and other engines have no billing mode: Aether reports no dollars
  for them to cap.
Known limitation: Aether names no plan for the current login, so a login
switched from a subscription with headroom to an API key is still read as a
subscription until its windows go stale. A stage started in that time has
no hard cap. The ledger still counts its dollars and stops the run once the
item budget is used up, but only when Claude Code reports cost, at turn end.
The decision is persisted before creation so a keyed retry keeps its frame;
Archon's original grant remains stored for accounting and team replacements.

Stages always state their primary model and no fallbacks. Aether inherits a
parent's fallback chain only alongside an inherited primary, so no fallback
can bypass this budget decision. Introducing stage fallback chains must
check every link before enabling an Aether hard cap.

Without a provable hard cap, disabled estimates refuse the stage with a
budget explanation. Without a hard cap, if a budgeted item's usage has
neither complete cost nor a counted estimate, Archon fails the run visibly and cancels its live
agents; configure pricing in Aether or select a cost-reporting model. Usage
that exhausts an item budget also stops its live run. Existing admission
and stage/replacement checks continue to count the ledger. Accounting is
event-driven: work already in progress can overshoot before its usage event
arrives. An unbudgeted stage makes no capability queries.

`archon cost` and the `cost_report` tool (`CostReport`) report the ledger
over a range of local days, grouped by day, repository (by name), pipeline,
model (`provider/model`), provider, item, stage or effort. `--since` and `--until` take a date
(`2026-09-01`) or whole days back from today (`7d`, `2w`): as a start, `7d`
is the last 7 days with today; as an end, `1d` ends yesterday, so `since Nd`
and `until Nd` never overlap. Hours are refused, since the ledger keeps days.
The default is the last 7 days, grouped by day. One SQL query sums
`spend_daily` for the rows and another for the total, in one read
transaction. The grouped query follows `delegated_agents` parent links to the
owning stage. A recorded delegate uses its own model and effort. An agent
whose effort was never recorded goes under `(no effort)`. Itemless spend
without stage or delegation records is reported under `(orchestrator)` in
model, provider and effort groupings, including any older unlinked helpers.
Each row and the total show provider-reported billing (`cost_usd`),
list-price/API-equivalent estimates (`estimated_cost_usd`), unclassified cost
(`unclassified_cost_usd`), and the budget-counted amount (`counted_usd`).
The `split` gives the lead (including the orchestrator) and recorded delegate
portions of the budget-counted amount. Unlinked orchestrator helpers remain
in the orchestrator's lead portion.
Aether's raw `cost_usd` is classified by `total.cost_basis`: `provider_reported`
is billing, `list_price` is an estimate, and `unknown` or `mixed` is
unclassified because no trustworthy split is supplied. Separate raw
`estimated_cost_usd` always contributes to the estimate column. Schema V5
labels existing agent rows `unknown`. Schema V7 records billed, list-price and
unclassified growth separately in each daily row. Later usage with a changed
basis cannot relabel amounts already charged, with one exception: a settled
total says every dollar of the agent's cost was provider-reported, so it
moves that agent's days to billed.
Mixed growth stays unclassified because Aether supplies no component amounts.
Daily rows predating V7 migrate as unclassified: the mutable cumulative basis
cannot recover their historical provenance. Raw costs and separate estimates
are preserved, and new growth is classified using its observed basis.
These labels do not change enforcement: raw `cost_usd` counts regardless
of basis, even with estimates disabled; only the separate API-equivalent
`estimated_cost_usd` is controlled by `limits.count_estimated_cost`.

Since Aether 1.0.9 a Codex (subscription) turn reports `cost_usd = 0`,
`cost_complete = false`, `cost_gap = "unpriced"` and its list-price dollars as
`estimated_cost_usd`, with a `list_price` basis; older records keep those
dollars in `cost_usd`. Archon reads the estimate as 0 when Aether omits it.
With the default `count_estimated_cost = true` budgets count both shapes alike,
so a Codex-heavy item stays bounded exactly as before. With it off, budgets
count billed dollars only: Codex adds $0 to the daily and total budgets, a
budgeted Codex stage is refused at spawn, and Codex usage on a budgeted item
stops its run as unaccounted. `budgets_enabled = false` overrides both: no
budget is enforced and spend is still recorded.

Learning and reports of what work cost do not follow that setting. Outcome
capture, model segments, model evidence, the finished item's cost told to the
orchestrator, initiative member costs and the finish-time run cost use the
API-equivalent total, `cost_usd + estimated_cost_usd` (`cost::API_EQUIVALENT`),
so model selection never sees a subscription model as free. `GetItem`, item
lists, `GetStage` and the status spend lines count as the budgets do. When the
budgets leave estimates out, the cost report also gives the API-equivalent
total as `≈ $X API-equivalent`, Aether's wording.
CLI status and MCP `queue_status` spend lines name these budget-counted totals.
A day's counted amount is what the daily budget counts for that day, and over
every day the total is what the total budget counts. Rows that do not add up to the total
fail the report instead of misstating spend. Spend with no owner in the
grouping (the orchestrator's, or an agent outside a stage for model and
stage) is one group with no key, shown as `-` in the CLI and `(none)` to the
orchestrator. The orchestrator's spend stays there under `model` too: the
ledger does not record the model it ran on, and the configured one may have
changed since. `CostReport` is served in standby too.

### 5.4 Trigger payloads to the orchestrator

`trigger {agent: orchestrator, source: "archon", payload}`. Triggers are
coalesced for `orchestrator.trigger_coalesce_ms` (default 2000) into one
payload. The batch is keyed `trg_<store>_<first>_<last>` over a persisted
event count; it goes out as `<batch key>_<orchestrator agent id>`, so retries
to one orchestrator dedupe and a retry to a replaced one is a fresh key (Aether
refuses a reused key aimed at another agent). Each event
is saved in kv `trigger_outbox` when it is pushed, before any coalescing, so
news waiting in the window survives an `archond` stop or crash. The outbox
also keeps the keyed batch, so a restart resumes it under the same key.
After a quiet spell, delivery waits the window from the first event. News
the operator waits on or must act on ends the window at once: an
`operator_answer`, a `chat_answer`, a `chat_merge_refused`, a
`merge_finished`, a `gate_opened`, an `item_blocked`, `lavish_feedback`, a
`budget`, a `message_cap_reached` and a stage's escalation
(`TriggerEvent::is_urgent`). So does the waking outcome of the last item
queued, dispatching or running (`triggers::hold_at_once`): no other outcome
is coming to share its turn. News pushed while a batch is delivered has
waited already and goes out right after it.

**Which news wakes the orchestrator.** A wake is a whole turn of the
orchestrator over its context, so the daemon spends one only on news the
orchestrator has something to do about. Every finished item reaches the
operator from the daemon itself, as an `Outcome` or `Blocker` feed entry
(§5.1), and its `item_finished` news is then either *waking* or *quiet*
(`executor::finish::announce`):

| Outcome | News |
| --- | --- |
| Failed, or the operator must act (a `Blocker`, a `BLOCKED:` result) | wakes |
| Succeeded with an `origin`: a GitHub thread is owed the result | wakes |
| Succeeded and tagged `notify` by whoever queued it | wakes |
| Succeeded otherwise, with no other item queued, dispatching or running | wakes unless `wake_on_success = false` |
| Succeeded otherwise, while other items are queued, dispatching or running | deferred, then wakes |
| Cancelled | quiet |

A success wakes by default because Aether's terminal UI shows only what the
orchestrator says, and Aether 1.0 has no way to add an entry to an agent's
chat without starting its turn. A deferred success is held in the outbox
with a `defer_until` at most five minutes ahead (`MAX_SUCCESS_DEFER`). It
wakes nothing until that time, and it rides with any news that wakes before
then, so the last item of a batch to finish reports all of them in one
turn. The check for other unfinished items and the hold are made under one
store lock, so the last success to finish always wakes.

A waking failure also carries `lesson_hint` (§19). An initiative's member
makes no `item_finished`: its initiative's `initiative_finished` wakes once
it is done or failed (§8.9), carrying each finished member's state, summary
and cost as `results`.

Every other event wakes: `agent_message`, `message_cap_reached`, `item_blocked`, `gate_opened`,
`operator_answer`, `chat_answer`, `chat_merge_refused`, `lavish_feedback`, `budget`,
`policy_violation`, `directives_restated`, `initiative_finished`, `pr_checks` (§8.7). A mirror's change of state
(§13.3) is quiet; a write into a mirror that was undone (`reverted`) wakes. `merge_finished` (§18.6) wakes when the orchestrator asked
for the merge or it came from the orchestrator's chat, and is quiet after
`archon merge` or `archon chat`'s `/merge`. Quiet news is saved in the outbox like any other and makes
no trigger by itself. It leaves with the next trigger there is, and an
operator message sends it at once, without the coalescing window
(`triggers::flush_quiet`, called before the message is delivered), deferred
news too. `flush_quiet` returns once Aether has the batch in flight and the
flushed one, or after 10 seconds while Aether is unreachable, so the turn
that answers the operator has read it. When it is keyed, the quiet
outcomes become one `items_finished` event at the end of the batch: item,
title, state, pull request and cost of the newest outcome of each item, at
most 20, with `more` counting the rest, and without an outcome the item no
longer shows (it was retried since).

An `agent_message` is one feed entry the daemon writes with the news, in
the same transaction (§5.5), so the orchestrator does not echo it: an
escalation shows in the conversation as a `Blocker`, a relay or info as
progress in `archon log`.

While the orchestrator is down this news is held. A new, revived or
adopted orchestrator gets a retry at once, and the held batches reach it in
order, each once under its key. `archon status` (and its `held_news` field)
shows how many events wait. Item outcomes do not wait: their `Blocker` or `Outcome` feed
entries reach the operator chat directly.

A long outage must not replay a day of history, so held news is compacted
when it is keyed into a batch. That happens when more than 10 events wait,
when any of them was pushed over an hour ago, or when news waited while
the supervisor created a fresh orchestrator generation: the next batch
then holds news the new agent inherits. News pushed after the generation
was created is news to it and is compacted only as usual. Adopting
Aether's successor or waking the agent in place keeps its context, so
neither forces compaction. Compaction:

- always keeps every `operator_answer`, `agent_message`, `message_cap_reached`, `chat_answer`,
  `chat_merge_refused`, `merge_finished` and `github_watch` (its walk stored
  the baseline, so no later walk tells its news again),
  every `lavish_feedback` whose report is still `open` in Lavish, every
  `gate_opened` whose question is still open, and every current
  `item_finished` with an `origin`, whose GitHub thread awaits the outcome;
- drops a `gate_opened` whose question was answered or withdrawn;
- drops an `item_finished` when a later one exists for the item, or the
  item no longer sits in the state it reports (it was retried or is gone),
  and an `item_blocked` when the item is no longer blocked;
- drops any other event older than an hour;
- then keeps the newest of the rest, up to 10 events in all.

Quiet outcomes are folded into their `items_finished` list before this and
are not counted against the 10.

What was dropped is counted by type in one `news_digest` event at the head
of the batch, which points to `list_queue`, `get_item` and `archon log` for
the detail. Nothing is dropped, and no digest is sent, when every event is
kept. Only news not yet keyed is compacted: a batch in flight is never
rewritten, so a retry under its key sends the same payload.

News held behind a stuck batch is also compacted by the same rules when a
push takes it past 40 events, so the outbox stays bounded however long the
batch in flight is retried. A later compaction folds that digest's counts
into its own, so one batch never carries two digests.

Aether refuses a trigger whose payload encodes to more than 2 MiB, and a
batch it refuses is dropped with a `System` note. So a batch is keyed from at
most 1 MiB of held events, the oldest that fit, the other half being room for
its directives and wrapping. Held news larger than that stays pending in
order and is keyed in the batches after it, on the same terms (compacted for
a new generation, quiet news with a flush). An event over 1 MiB by itself
goes alone.

An `operator_answer` includes the stored question context, with `question_text`
clipped to 512 characters (including an ellipsis). Its summary starts with
`Q<number> answered:` and includes the answer and question excerpt. Older queued
answers without context remain readable and use their question id in the summary.

```json
{"archon": 1, "events": [
  {"type": "item_finished", "item": "qi_…", "title": "…", "state": "succeeded",
   "summary": "PR #42 opened: …", "pr_url": "…", "cost_usd": 3.12,
   "origin": {"repository": "owner/name", "number": 7}},
  {"type": "item_blocked", "item": "qi_…", "reason": "dependency qi_… failed"},
  {"type": "operator_answer", "question": "q_…", "text": "yes", "number": 12,
   "question_text": "Ship to prod?", "options": ["yes", "no"], "item": "qi_…",
   "asked_at": "2026-10-16T09:00:00Z"},
  {"type": "gate_opened", "question": "q_…", "number": 7, "item": "qi_…", "title": "…",
   "subject": "proposal", "asks": "Approve the direction proposed for this item?",
   "summary": "…the stage's summary, at most 600 characters…",
   "page": "http://127.0.0.1:4455/session/…",
   "reply": "`/answer 7 approve` (a note may follow), `/answer 7 reject` to cancel the item, or …"},
  {"type": "chat_answer", "number": 7, "applied": true, "text": "approve"},
  {"type": "chat_merge_refused", "text": "…why the `/merge` was not applied…"},
  {"type": "merge_finished", "item": "qi_…", "pr_url": "https://github.com/…/pull/7",
   "merged": true, "text": "Merged … at 1a2b3c4 (squash) on …"},
  {"type": "lavish_feedback", "report": "rpt_…", "item": "qi_…",
   "prompts": ["…"], "text": "…the poll output without its dom_snapshot…"},
  {"type": "budget", "scope": "daily", "spent_usd": 51.0, "limit_usd": 50.0},
  {"type": "policy_violation", "agent": "agt_…", "model": "…", "action": "cancelled"},
  {"type": "mirror", "repo": "api", "state": "stale", "detail": "…git's error…"},
  {"type": "directives_restated", "reason": "your context was compacted"},
  {"type": "watchdog", "text": "…the stall watch's nudge, or what its interrupt cut off (§16)…"},
  {"type": "news_digest", "dropped": {"item_finished": 12, "item_blocked": 3},
   "note": "15 older or no longer actionable news events were left out. …"},
  {"type": "items_finished", "more": 4, "items": [
    {"item": "qi_…", "title": "…", "state": "succeeded", "pr_url": "…", "cost_usd": 0.41}]}
 ],
 "directives": [{"id": "dir_…", "text": "auto-merge docs fixes today", "source": "operator",
                 "set_at": "…", "expires_at": "…"}],
 "directive_changes": {"set": [{"id": "dir_…", "text": "…"}], "cleared": [{"id": "dir_…", "text": "…"}]},
 "directives_in_force": 3,
 "summary": "9 events: item finished: qi_… succeeded, item blocked: qi_…, …"}
```

A payload carries `directives` or `directive_changes`, never both, and
neither when nothing changed (below). A `watchdog` event is sent alone and
at once, outside the batches above, with no directives: it must reach the
inbox before the interrupt it announces.

The top-level `summary` is a derived display label, at most 160 characters,
with whitespace collapsed and Unicode control/format characters removed.
It names the single event or the count and labels of a batch. Full event
bodies and directives remain authoritative and are retained unchanged.

**Directives in a payload** (§18.5). Restating every directive in every
trigger was most of a typical payload, so they are sent in full once per
orchestrator generation and as changes after that. The first trigger of a
generation carries `directives`, all in force. A later one carries
`directive_changes` (`set`, `cleared`: withdrawn or expired) when something
changed since the trigger before, and no directive field when nothing did.
Every trigger carries `directives_in_force`, the count: an orchestrator
that holds fewer reads them with `autonomy_policy`. What the current
generation was told is kept in kv `trigger_directives_told` and decided when
a batch is keyed, so a retry under the batch's key sends the same payload.

Whenever the orchestrator may have lost them, the next trigger states them
all again and says why in a `directives_restated` event, and when any
directive is in force that trigger is sent at once, so no request is acted
on without them:

- a new generation (created, or replaced after a failure);
- a revival of the same agent from its checkpoint, which may predate them;
- Aether's `compaction.completed` on the orchestrator's stream: its older
  context became a summary.

An orchestrator an earlier Archon started has a prompt that expects every
directive in every trigger, so it keeps getting them in full: kv
`trigger_directive_changes_from` holds the first generation this build
started, and only that one and later ones are sent changes.

`gate_opened` is pushed when an operator gate's question is recorded
(§18.3), under the same store lock, so the orchestrator can restate the gate
in its chat as text: `number` is the question's `Q<n>`, `subject` is
`proposal` or `report`, `page` is the Lavish URL or file path on `archond`'s
machine, and `reply` spells the answers out in the vocabulary of
`GateDecision::from_answer`, as `/answer <n> …` in dedicated mode and
`archon answer <n> …` in shared mode (§5.2). `title` is clipped to 200
characters, `summary` to 600 and `page` to 300. `chat_answer` reports what
`archond` did with an operator `/answer` (§5.2): `number` is absent when the
command named no recorded question, and `text` is the answer applied or the
reason it was not, at most 500 characters. `merge_finished` says how a
merge the operator asked for ended (§18.6), with the text of its feed
entry, and `chat_merge_refused` why an operator `/merge` began none.

Stage-level progress never triggers the orchestrator. It stays in the store
and is visible with `get_item` and `get_stage`.

### 5.5 Messages from agents to the orchestrator

`message_orchestrator` is the stage-agent exception to Archon's mutation
tool restrictions: it is exposed in both guarded and yolo modes. Arguments
are required `text` (non-blank, at most 4096 Unicode characters) and optional
`kind` (`relay`, `escalation`, `info`; default `info`). The MCP server reads
the caller from Aether's out-of-band `params._meta["aether/agent_id"]`,
enabled by `send_caller_meta = true` in the Archon server registration.
The Archon Unix socket is owner-only (0600 inside a private directory):
caller metadata authenticates routing within that trust boundary, not against
arbitrary processes running as the same OS user. Socket clients of that user
can supply caller identity; the daemon checks it against recorded stage ownership.
Caller identity is not an argument the model can supply; missing metadata,
unknown callers and settled stage callers are refused visibly.

Archond resolves the caller's stage and records the message in the feed
for the operator to read as it is: `From <stage> (<sender>; <kind>): <text>`,
the whole text, as a `Blocker` for an escalation, which the conversation
shows, and as `Progress` for a relay or info. The orchestrator therefore
never repeats a message to the operator; it acts on it. The news event
carries item, pipeline run, stage run, stage, attempt, agent, kind, text and
original sender. One SQLite transaction commits the feed entry, the
sender's count and the `agent_message` news event in the durable outbox.
A sender's count is capped at `[limits] max_agent_messages` (20 by
default), and so is each run node's count of external messages; the
refusal names the key, the cap and the agent whose allowance is used up,
which is the sender even when it relays for an agent it delegated to.
Past the cap a sender keeps `ESCALATION_RESERVE` (3) escalations, counted
apart from its allowance. Each orchestrator `send_message` to a live stage
agent, seen in its inbox, and each steer note to its stage grants it one
reply that is charged before its allowance, at most `MAX_REPLY_GRANTS` (3)
held at once; a replayed inbox delivery grants nothing. A stage agent's
first refusal commits, in one transaction, a `Blocker` feed entry, the
`message_cap:<agent>` record and a `message_cap_reached` news event that
skips the coalescing window, so the orchestrator hears of it once per agent.
`get_item` and `status` list the records of stages still running. The receipt is the feed entry id. The tool does no Aether
I/O and does not settle the stage. Stage instructions and the receipt say
to continue working: ending a turn would complete the stage, and sending
a counted message is never a reason to wait or end it. Clarification questions
(`kind=question`) bypass all count caps before allowance charging. The feed/outbox
transaction also persists `clarification:<id>` in Store kv. `get_item` lists the
full history; status lists open questions. A marked live inbox answer or steer
note resolves its question. A dispatch maintenance pass records an unanswered
question's fallback after `clarification_timeout_minutes` (default 30). A
question no orchestrator can answer (none recorded, no live agent in Aether,
or blocked on spent quota) records its fallback at once with the reason. Active
operator directives with `clarifications=proceed` also settle questions
immediately, including ones already open. Clearing or expiration revokes
future authorization.
An immediate assumption is in the receipt and in the same durable outbox as a
timed fallback. The resolved record stays pending until Aether acknowledges
its keyed note. Dispatch retries each pending note independently against the
asking agent's current attempt, which a kept agent (§6.7) can move on to.
Open questions and pending fallback deliveries keep the watchdog off their askers.
These assumptions are retained for subsequent stage prompts and the final review.

The fleet pump parses message content and sender from `inbox.delivered`.
An authenticated Aether `user` sender becomes `original_sender.actor =
"operator"`; agent senders retain their id. A stage's `relay` gets operator
provenance only if its text exactly matches the latest operator message
the fleet pump observed in that stage's inbox. If observation has not
caught up, provenance stays with the stage agent. `relay` alone grants no
operator authorization. Escalations need an orchestrator decision; info
is low priority. Replies use existing Aether messaging, retry guidance or
new items, without making the stage wait.

Messages addressed to a passive run node follow the same recording and
news path, with `addressed_to_run_node` naming the recipient. The item and
run belong to that recipient; stage fields are included when the sending
agent belongs to a stage of that run. Operator inbox messages use `relay`,
other senders use `info`. A persisted per-node inbox cursor commits with
the event, so replay cannot duplicate it. Retired nodes remain routable:
pruning moves their normal index to a minimal routing tombstone retained until 14 days after run
completion.
For a node whose mapping was pruned by an older Archon (or whose create
reply has not been recorded yet), the pump recovers routing from Aether's
`archon-run` role and scope labels, validated against the stored run.

Both paths share a durable cap of 20 accepted messages per sending agent;
operator and system inbox messages have a separate cap of 20 per run node.
The tool returns a clear error above the cap. Invalid or excess run-node
messages produce an idempotent refusal to the sending agent, or a notice
in the operator feed. Accepted messages share the normal trigger coalescing
window, which an escalation ends (§5.4), and remain pinned through
compaction until delivery. Counts and
routing tombstones are kept through the late-message window. Message counts
remain durable so restarts or routing recovery cannot reset limits.

## 6. State machines

### 6.1 Queue item (`archon_core::queue::QueueState`)

```
            enqueue
               │
               ▼
   ┌──────▶ queued ──────────────┬──────────────┐
   │ retry    │ dispatcher picks │ dep failed/   │ cancel
   │          ▼                  │ cancelled     ▼
   │     dispatching ───────┐    ▼           cancelled ◀─┐
   │          │ run created │  blocked ──unblock──▶ queued
   │          ▼             │    └── cancel ──────────────┘
   │       running ─────────┼── cancel ──▶ cancelled
   │          │             │
   │   ┌──────┴──────┐      │ worktree/spawn error
   │   ▼             ▼      ▼
   ├ failed ◀──── (run failed)
   └ succeeded (run succeeded)
```

The legal edges are implemented in `QueueState::can_transition_to`:

- `queued` can go to `dispatching`, `blocked` or `cancelled`.
- `dispatching` can go to `running`, `failed` or `cancelled`.
- `running` can go to `succeeded`, `failed` or `cancelled`.
- `blocked` can go to `queued` or `cancelled`.
- `failed`, `cancelled` and `succeeded` can go back to `queued` (operator or
  orchestrator retry; the `retry` edge above). Until 1.1 `succeeded` was
  final. A retried `succeeded` item runs again in its worktree and on its
  branch (a fresh retry forks a new branch from the base), delivers into the
  pull request it has, and the retry is a `retry_after_done` correction of
  the run that had passed (§19), written with the transition. A dependent
  still queued waits for it to succeed again; one that already started goes
  on. A `succeeded` review-only item (§18.6) that any item depends on is
  retried only to deliver a review post it kept, as a stack on it ships on
  the strength of its pass. Until it is retried, a `succeeded` item takes no
  steer or update.

When a dependency fails or is cancelled, its dependents move to `blocked` and
the orchestrator gets an `item_blocked` trigger. When a dependency is retried,
its blocked dependents move back to `queued`.

### 6.2 Pipeline run (`RunState`)

`running{stage_id, attempt}` ends in `succeeded{summary}`,
`failed{stage_id, error}` or `cancelled{reason}`. Between stages it may wait
in `awaiting_operator{stage_id, attempt, subject}` for an operator gate
(§18.3); it holds no agent slot there, and its item stays `running`. A run
belongs to exactly one item and an item has at most one non-terminal run.
A run stays `running` at its last stage while archond delivers its change,
and one whose delivery is refused fails with the stage id `ship`, a step no
agent runs (§8.7). A retry creates a new run: in the item's kept worktree, or, for a fresh retry,
in a new worktree off the base branch (§13).

### 6.3 Stage run (`StageState`)

`spawning` → `running` → `completed | failed | cancelled | timed_out`.

- `spawning` is persisted **before** `create_agent`, with the exact request
  in `kv.spawn_request:<stage run id>`; the run node it is parented under,
  and the network it states (no wider than the node's or Aether's default
  at that moment), are written into that request before the first send
  (§4.5). The request is read until the stage is terminal (its `deadline`
  drives the daemon timer below), then pruned (§16). How a failed
  `create_agent` is handled depends on the error:
  - No answer (`ArchonError::Unavailable`): re-issued under the same
    idempotency key with the same stored request, for as long as it takes.
  - A transport error (`Protocol`, `Io`) or Aether's `internal` code: a
    failure inside the link or inside Aether, not a verdict on the request.
    It is re-issued the same way, and after 5 failures in a row the stage
    run is `failed` with the last error (`create_agent kept failing: …`) as
    an infrastructure failure: no agent ran, so the slot gets
    `limits.infra_retries` and the run is not a scored loss.
  - A failure on a full disk (its text says `database or disk is full`,
    `No space left on device` or `ENOSPC`, whatever the code): the stage
    run stays `spawning`, and the disk hold (§7.3) engages. It is re-issued
    under the same key once the hold ends, so tries are at least the hold's
    5 minutes apart. After 5 such failures the stage run is `failed`, and
    its pipeline run fails with a `Blocker`: Archon's disk had room for each
    retry, so the full disk is likely Aether's, which Archon cannot read.
    If its pipeline run has finished, the stage run is `cancelled` at once
    instead: the run needs no agent, and Aether created none.
  - Any other refusal (`not_found`, `invalid_transition`,
    `invalid_argument`, `unavailable`, `incompatible`, `unauthorized`): the
    stage run is `failed` and the error is kept. A model policy refusal also
    posts a `Blocker` (§7.4).
  - A failure of Archon's own store stops the work (§16).
- `timed_out`: Archon sets the Aether `deadline`, and a daemon timer also
  cancels the agent at `deadline + 60s` if Aether has not settled it. An
  `agent.failed` whose event time is at or past the deadline (Aether's own
  `deadline of …` stop) is no `infra` failure: the slot's first such stop
  wakes the same agent in place with a 10-minute deadline of its own, told
  to commit what works and report, and spends no `limits.infra_retries`.
  The run it was woken from settles `timed_out`, marked as no failure of
  the model; the woken run settles on the agent's answer. A refused wake,
  a second stop at a deadline, or any failure of the woken run settles for
  good, with no fresh agent. One stamped earlier stays `infra` however late
  Archon receives it. As the contract's reserve begins (a fifth of the
  stage's effective window, at least 10 minutes and never over half) before
  its stored deadline, the sweep sends the running agent one warning
  to commit what works and report (a run woken at its deadline gets none);
  a send Aether did not answer is repeated by the next sweep.
  After the cancel (and for an agent Aether forgot) the sweep reads the
  task: if the agent had already completed or failed it, that result settles
  the stage instead, so a verdict whose earlier settle failed is not lost to
  the timeout. A task that reads cancelled is Archon's own cancel and keeps
  `timed_out`. A read that fails for a passing reason (no answer, local I/O,
  a garbled reply, Aether's `internal`) waits for the next sweep; a refused
  one settles `timed_out`. The watchdog's
  `infra` stall failure follows the same rule.
  A tree Aether holds (an agent `blocked` on a usage limit or credentials,
  or waiting for an approval) is suspended, not failed: when its deadline
  is less than 10 min away, read at most once a minute, or already past,
  archond moves it to 30 min from now, in Aether (the lead and every live
  agent beneath it whose deadline is lower, one by one when Aether cannot
  update a subtree) and in the stored request, and
  never times it out while held. When Aether reports a reviewer blocked on
  quota or a usage limit for 3 minutes, archond looks for a model named in
  the stage's review contract or delegation policy on another provider with
  confirmed headroom. It switches the existing reviewer to that model and
  rechecks its eligibility before releasing the hold on the next sweep.
  The reviewer keeps its scope, instructions and task ID,
  so the lead keeps waiting for the same task. The review check attributes
  the verdict to the model running when the task completed, using its
  recorded execution history when available.
  If archond cannot find an eligible model, it reports the
  block to the lead once per wait and keeps checking. The sweep runs every
  30 seconds on its own worker (`executor::quota_wait::watch`), apart from
  dispatch. Each time it starts
  a check of every running stage as a task of its own and waits for none,
  so no stage delays another's check; a stage whose last check still runs
  is passed over. A check waits at most 10 seconds for each request to
  Aether (20 for the listing of a stage's agents, which is two); an
  unanswered read keeps the wait as recorded and is asked again next time.
  A check with no wait due for intervention finishes within one period.
  A wait recorded ahead of the clock starts over at the next observation.
  Archond rechecks the reviewer's block before reporting or intervening.
  When any agent of a running stage's tree gets a new child, every live
  agent beneath the lead with a deadline below the stored one is raised to
  it. The read and the raise run under the stage's steering lock, as every
  deadline move does, so they are one compare-and-raise that lowers no
  extension.
  A later deadline a steer stored is kept,
  and sent to Aether again if the steer landed while the move was in flight.
  An agent `blocked` for inspection is moved on in the same way only while
  the stage watchdog is on, because the watchdog resumes it or fails its
  stage. With the watchdog off it keeps its deadline, so it cannot wait
  forever.
- `infra` failures (`agent.failed` before its task settles, or Aether restart
  recovery failures) get `limits.infra_retries` (default 1) automatic
  retries. These retries do not count against a stage's `max_attempts`.
  The first one wakes the failed agent in place (Aether's `wake_agent`) when
  Aether still has it, with a note that names the failure and asks it to
  continue: it keeps its worktree, transcript and history. A woken agent has
  no task, so it answers with its final message, read like a resumed
  attempt's (§6.7), and is stopped once that settles. An end of its agent
  dated before the woken or resumed run started, such as the failure it was
  woken from replayed after a crash, ended the earlier run and is ignored;
  a failed agent the sweep finds keeps Aether's error, so its retry still
  waits out a passing cause. Only when Aether
  refuses the wake does a fresh agent start. A kept agent resumed for a
  later attempt is woken the same way, and its cost splits at each hand-off
  and wake. A stall, and a failure of an agent already woken, gets a fresh
  agent. The wake is tried once per slot,
  and a wake that took counts apart from the cold retries: it does not use
  up the slot's re-spawn. A failure whose error names a cause that clears
  with time (an unavailable or overloaded engine, a rate or usage limit) is
  waited out: the retry is issued 5 min later, and its deadline moves by the
  same wait. A failure on the engine's login (`Auth:`, `authenticat`,
  `unauthorized`, `not logged in`, `login expired`, `oauth`, `credential`)
  holds the engine instead (§7.3): its replacement wakes the same agent
  once the engine logs in again, spends no `limits.infra_retries` and is
  not the slot's one infrastructure wake. A slot is woken so up to 48
  times; past that the failure is final. Such failures are no model
  evidence: `model_evidence` leaves them out.
- **Stage hang guard.** A stage has no wall-clock limit: `timeout_minutes`,
  `stage_timeouts`, `[limits] max_stage_timeout_minutes`,
  `learned_stage_timeouts` and `refresh_stage_timeout_minutes` still parse
  but stop nothing, and `steer_item`'s `extend_minutes` is refused with why.
  Each sweep stops a `running` stage whose lead and descendants have shown
  no progress for `limits.hang_minutes` (default 30; 0 turns it off). The
  `fleet` stream (§4.6) records turn and tool events, usage, questions,
  nonblank assistant messages, inbox consumption, and task and agent
  state changes. Lease renewals do not count. Archon rechecks the tree and
  its latest progress before recording a stall and cancelling the lead.
  A tool call still open, read from Aether
  for each agent of the tree, is progress up to its own
  limit (`hung_tool_minutes`, or `hung_check_minutes` for a known long
  check). Of its transcript messages, only nonblank assistant text refreshes
  that timer. A tree with an operator gate or question open, or that Aether
  holds (an approval, a quota or credentials block, an inspection), is not
  judged. The guard reads the lead's tree at most once a minute, and only
  once the lead itself was silent for the window. The stop is a stall: the
  stage fails `infra` with "agent stalled: stopped by the hang guard after
  no progress for N min (limits.hang_minutes = W); last activity: `<event
  type>` from <agent> at <time>", which the feed and the item's outcome
  show and `limits.infra_retries` retries. Stage minutes stay visible in
  `get_item` and `timing_report`. While the guard is on, the watchdog below
  stops nothing on its own: a tree it finds stalled is left to the guard,
  and a lead it finds hung in a call is interrupted and woken only once the
  call is quiet past the window too, archond's stream has heard nothing of
  the tree for the window and no other call of it is open within its
  limit (Aether's `last_event_at` is not asked: lease renewals advance it).
  Hung again, the stage stops with the guard's reason above. Only an item's `deadline` stops a stage on
  time. The sweep migrates legacy stage deadlines to the item's deadline, or
  without one to a seven-day Aether park. A lead stopped by an obsolete
  deadline wakes in place on its existing model and effort. Archon renews
  the park on resume and again when it has at most a day left, and stores
  the resulting deadline for future sweeps. Retrying a pending child
  deadline cap leaves the lead eligible for a held extension on the same
  sweep.
- **Stage watchdog.** Each sweep checks every `running` stage's agent tree.
  A tree is stalled when Aether holds one of its agents `running`, none of
  its engines is alive, and the fleet stream heard no progress from the
  tree for `limits.stall_minutes` (default 20). An
  Aether that does not report `engine_alive` cannot tell a turn in flight
  from a dead one, so its trees are judged by silence alone, for
  `limits.stall_fallback_minutes` (default 45). A tree is never stalled
  while an operator gate or question of its item is open, while one of its
  agents waits for an approval or is `blocked`, while any of its engines is
  reported alive (a turn in flight), or while none of its agents is
  `running` (it waits on a wake: a task, a message or a deadline). Archond
  starts a tree's silence when it first looks, so a restart restarts the
  watch, and reads a silent tree from Aether at most once a minute.
  An agent Aether `blocked` for inspection is not held: no person is asked
  about it. Aether blocks an agent for inspection when one of its tool calls
  has no known outcome, as when an older aetherd restarted mid-command. Once
  archond's own stream has heard nothing of the tree for `stall_minutes`
  (Aether's `last_event_at` is not used here, as moving a held deadline
  restarts it), and no gate or question of
  its item is open, archond sends each such agent a note and then resumes it
  (Aether's `resume`, not a subtree resume). The note says the command's
  outcome is unknown, so the agent should check the state it would have
  changed before repeating it. The feed tells of each resume. If Aether
  refuses to resume an agent, archond reads that agent again; if it is no
  longer blocked for inspection, someone else resumed it, and the others are
  still resumed. If the tree then has no agent blocked for inspection, the
  stage goes on.
  Otherwise the stage fails at once as `infra` ("agent stalled: Aether
  blocked it for inspection … and refused to resume it: …"), so
  `limits.infra_retries` wakes or replaces it. If Aether does not answer,
  the next sweep tries again.
  Some holds have no cause Aether names: not an approval, a usage or quota
  limit (`exhausted`), or credentials. When such a hold, with no gate or
  question open, has been silent for `stall_fallback_minutes`, the
  orchestrator gets one escalation message per stage run. The stage is
  never stopped for it. A stalled stage is cancelled and settles as an `infra` failure
  ("agent stalled: no engine and no events for N min"; recorded before the
  cancel goes out, so the cancel's own events settle it the same way), so
  `limits.infra_retries` re-spawns it on the same worktree once; a second
  stall is final. The retry shows in the feed, and the failure in the
  stage's error in `get_item` and the item's outcome. `stall_minutes = 0`
  turns the watchdog off.
  A lead stuck in one tool call keeps its engine alive and its lease
  renewed, so the silence above never comes. Once archond's own stream has
  heard nothing of a `running` tree that nothing holds for
  `limits.hung_tool_minutes` (default 20; mail delivered to an agent is
  not activity), archond reads the lead's newest tool, message and turn
  events from Aether (`get_events` newest first). A call with no outcome
  in the current turn and no event of the lead since for that long, or
  `limits.hung_check_minutes` (default 60) when its command is a known long
  check (`make ci`, `cargo test`, `pytest`, `gh run watch`,
  `gh pr checks --watch`, ...), is hung. Calls to Aether's
  own tools (`wait_for`, `delegate`, `ask_user`) never are, and a kept agent
  resumed for a fix (§6.7) is never interrupted, as its turn's end is its
  answer. The first hang of a stage run interrupts the lead's turn
  (Aether's `interrupt`) and sends it a note naming the call and saying to
  continue; the stage run's mark is written first, so a failed write wakes
  nothing, and a corrupt mark counts as one earlier wake of that stage run
  alone. A note that cannot be sent stops the stage. A hang seen at
  least the limit after that interrupt stops the stage like a stall
  ("agent stalled: tool call … hung again …"), so `limits.infra_retries`
  retries it; neither step is model evidence. Each step posts a stage
  `info` message to the orchestrator. `hung_tool_minutes = 0` turns this
  check off, as does `stall_minutes = 0`.
- A stage that failed on a full disk gets up to 5 re-spawns of its own.
  Its error text must say so, as above, and come from Aether's
  infrastructure (`infra`). A failure the agent reported itself counts only
  if a watched path also has less than 1 GiB free: text an agent wrote may
  quote an `ENOSPC` it merely saw, and then fails as the agent's own. They
  do not use up `limits.infra_retries` or `max_attempts`. The failure
  engages the disk hold (§7.3), and the replacement is reserved at once but
  issued only when the hold ends. Each slot counts its infra and its
  disk-full retries apart, by the error of each run it replaced.
- **What a delegating stage agent left running is stopped before the run
  goes on.** Aether cancels an agent's children with the agent, but not
  when its task completes or fails, so a lead that settled while a child
  still ran would leave it writing beside the next stage, or beside its own
  replacement. A stage run whose agent could delegate (its stored request
  has `leaf: false`, or the request is gone) therefore owes a stop when it
  settles, whatever the outcome: `kv.descendant_stop:<stage run id>`, with
  the run, the agent and the settle time, is written under the same store
  lock as the settle and before it, and before a replacement is reserved: a
  crash in between leaves a stop too many, never one too few. While a run
  has one, none of its `spawning` stages is issued.
  The dispatcher pays it in two steps. Once the agent's own turn has ended
  (it is left up to 60 s to end it, as a retiring run node leaves it,
  §4.5), Archon sends `cancel` for the agent, once: Aether applies a
  `cancel` of an agent that already ended to every live agent beneath it,
  at any depth, and keeps it pending until they have ended. Aether's
  answer (or `not_found`) is stored in the record as `cancelled_at`. The
  cancel is cooperative, so the answer does not mean anything has stopped:
  each later dispatcher pass lists the agent's Aether run once and keeps
  the record while any agent beneath it is in a non-terminal state. An
  agent's end wakes the dispatcher (§4.6), so the wait ends with the last
  of them rather than with the next tick. Only then is the record deleted
  and the stages that waited issued. No answer or a transport error, to
  the `cancel` or to the listing, leaves it owed, for the next dispatcher
  pass or the next `archond`. A stop still unconfirmed 120 s after the
  cancel posts one `Blocker` naming the agents that still run, the lead
  among them when it is an unresumed lead still running (§6.7); the run
  keeps waiting and a `System` entry says when it goes on. Any other
  refusal of the `cancel` fails the run with a `Blocker`, and the run
  node's retirement then cancels the whole subtree. A leaf stage agent
  owes nothing.

### 6.4 RunDriver (pipeline engine)

The driver is a pure state machine: `(spec, run, stage_runs) × input → actions`.

```rust
pub enum EngineAction {
    Spawn { stage_id: String, attempt: u32, fan_index: u32, choice: ModelChoice, prompt: String },
    CancelStage { stage_run: StageRunId, reason: String },
    AwaitOperator(OperatorWait),      // a gated stage passed; §18.3
    MergeTeam(MergePlan),             // a team stage passed; §13.1
    Ship(ShipPlan),                   // every stage passed; archond delivers, §8.7
    Finish { state: RunState },
}
```

Per stage:

1. Spawn `fan_out` agents, using choices from `model_plan[stage]`. With fewer
   choices than slots, cycle through them.
2. Wait until all of them are terminal. A `gate = none` stage succeeds when
   every agent completed. For gated stages, the `Verdict`s of completed agents
   are evaluated: `all_pass` needs every verdict to be `pass`, `majority`
   needs more than half, and `any` needs at least one. `unknown` counts as
   fail. A passing `test` stage with `scenarios = "strict"` passes only if
   its structured `scenarios` all have status `pass` and cover every
   `expected` id, neither list empty; otherwise it is a product defect that
   finishes `failed{stage_id, error}` at once, with no `on_fail` loop
   (`scenarios.rs`; [PIPELINES.md](PIPELINES.md#strict-scenarios)).
3. On success, go to the next stage. After the last one, a pipeline with
   `[pipeline.ship]` emits `Ship` and waits for `on_shipped(outcome)`:
   `Shipped` finishes `succeeded`, `Failed` finishes
   `failed{stage_id: "ship", error}`. Any other run finishes `succeeded` at
   once. The summary is the last stage's summaries joined, then the
   delivery's `SHIPPED:` line. A stage the item's knobs gate
   (`RunDriver::with_gates`) first waits for the operator's decision, which
   `on_operator_decision` applies: go on, re-enter a stage with the feedback,
   or finish `cancelled` (§18.3). A revision resets the `on_fail` loop counts
   of the stage it re-enters and of every later stage.
4. On failure with `on_fail.goto = X`, while the loop count is below
   `on_fail.max_loops`, re-enter stage X with `attempt + 1` and
   `{{feedback}}` set to the failing agents' summaries and findings. With
   `on_fail.when = "environment_finding"` the loop is taken only when a
   completed member's settled verdict reads `Fail` and the findings that
   verdict came with hold one with `"fault": "environment"`
   (`StageRun::verdict_names_environment`: the result's
   `structured.findings`, or the final restatement's when that stands over
   the result, §8.6); a verdict that reads `Unknown` never takes it,
   whatever its findings name. Otherwise the run finishes `failed` at the
   stage, its error saying X was not re-run (`RunDriver::loop_withheld`).
   When the
   loops are exhausted, or there is no `goto`, finish with
   `failed{stage_id, error}`.

Feedback, from a loop or an operator revision, always reaches the re-entered
stage: when its prompt has no `{{feedback}}` placeholder,
`sections::context` appends it under `## Feedback to address`.

A passed `team` stage does not advance at once: the driver emits
`MergeTeam` and waits for `on_team_merged(stage, attempt, outcome)`.
`Merged` goes on as step 3. `Conflict { role, files }` fails the stage as
step 4, with the conflicted files as the feedback (§13.1).

A team stage has no gate, so one role that settles other than completed
(failed, timed out, cancelled) dooms the attempt. The driver does not wait
for the other roles: it treats each still-running sibling as cancelled,
with the reason `cancelled because role `api` failed in team stage `build`
attempt 1` as its summary, and decides the stage at once. It emits a
`CancelStage` per sibling with that reason, once each (`cancelling`),
together with the decision: a loop's `Spawn`s, or `Finish`. The failure
headline names each role and how it ended (`role `api` failed, role `ui`
was cancelled`), and so does the `on_fail` feedback. A resumed driver owes
the same cancels until the stage runs are persisted cancelled, so a crash
between the decision and the cancels loses neither. `respawn` returns
`None` for a slot of a doomed attempt.

`RunDriver::resume(spec, run, stage_runs)` rebuilds the driver after a
restart. Every decision derives from persisted stage runs, recorded gate
decisions (`record_decision`), recorded team merge outcomes
(`record_merge`) and the recorded delivery outcome (`record_ship`), and the
driver has no hidden state.

An infra retry (§6.3) is not a settle: `RunDriver::respawn(failed, all)`
returns the slot's original `SpawnPlan` (or `None` if the run is already
decided), and the executor persists the failure and the new stage run in one
transaction. The newest stage run of a slot supersedes older ones.

### 6.5 Stage hand-off

A stage starts with what the stages before it reported, so it does not
spend its first turns finding that out again. `sections::context` appends
`## Handoff from earlier stages` to the rendered prompt: one entry per
earlier stage with a summary, and one for the stage's own last attempt when
it is re-entered. Stages the prompt already shows are left out: one its
template names as `{{previous.<id>.summary}}`, the proposal (it has its own
section, §18.3), and what the change report covers for a ship stage or
lists itself.

The digest is bounded: at most 1,200 characters per stage and 4,000 in all
(`HANDOFF_STAGE_CHARS`, `HANDOFF_TOTAL_CHARS`). When the budget runs out the
nearest stages are kept, and the entries stay in pipeline order. A stage a
steer skipped (§6.6) has no entry. The digest is prompt text, appended
after rendering, so a summary is never read as a template; the workspace is
stated to be the truth where the two differ.

### 6.6 Steering

A steer changes an item without cancelling it (`Request::SteerItem`,
`archon_core::steer::Steer`). The orchestrator steers through `steer_item`,
the operator through `archon queue steer`; a helper or a stage agent is
refused (§11). `Steer::check` refuses one that changes nothing.

| Field | On a running item | On an item with no live run |
| --- | --- | --- |
| `note` | Amends the brief (`## Amendment (<UTC time>)`) and the run's `task.brief`, so every prompt rendered from then on has it. Every live stage agent is sent it, and so is every live agent beneath one: an operator's note as their relayed message, headed "Archon relays the operator's steer", an orchestrator's as Archon's note. | Amends the brief. |
| `model`, `effort` (+ `stage`) | Changes every choice of the stage in the item's plan, checked against the model policy (§7.4), and patches the stage's live agents. `stage` defaults to the running stage. | Changes the plan; `stage` is required. |
| `budget_usd` | Sets the item's cap. A live agent that carries a cap of its own gets the difference, a team's roles each their share; a live agent beneath it whose cap is lower is raised to the same. | Sets the item's cap. |
| `extend_minutes` | Retired: refused with why, since a stage has no time limit to extend (§6.3). | Refused. |
| `abort` (`then`: `retry`, `skip`, `goto`) | Ends the running attempt of `stage` as cancelled without judging it; the run then retries the stage, goes past it, or goes to the named stage. On a stage that has not started, only `skip`: the run passes the stage over when it reaches it. | Refused. |
| `insert_stage {stage, from?, after?}` | Puts a copy of stage `stage` of pipeline `from` (the item's own when left out) among the stages that have not started: after `after`, or before the first of them. | The same, for every later run. A failed item is queued again (below). |
| `switch_pipeline` | Replaces the stages that have not started with what the named pipeline runs after the stages both share. | The same, for every later run. A failed item is queued again. |

Refusals name the reason. A stage that already started keeps its shape: an
insert lands after the last started stage, a switch keeps every started
stage, and a stage that ran and is not running now can be neither aborted
nor removed (abort the running stage with `goto` to run it again). A stage
that passed and waits at an operator gate is decided at its gate, not
aborted. A switch on a run under way leaves out the new pipeline's
proposal stage, since the run is past it. A switch to a pipeline with
another workspace mode, or one that leaves nothing to run, is refused; so
is a team stage for a run that was started without team worktrees. A stage
an insert or a switch carries in that wrote its own pipeline's ship record
writes the run's when it runs after the stage the run shipped from so far
(`reshape::ship_after`), and an insert that would commit after the ship
record is refused. A switch drops the review and ship record the old
pipeline declared on a stage it does not keep, even where a new stage has
that id, so the new pipeline's own declarations apply. The result must
pass the model policy and the autonomy ceiling: a steer cannot take out the
review an enqueue could not leave out (§18.2). The item's review level follows the stages it keeps,
and a steer that moves it says so in its record ("raised the review level
from none to standard"). An item that is dispatching is refused with "steer
it again in a moment", a succeeded one always, and a cancelled one for a
shape change (retry it first).

**How a live run takes a steer.** `executor::steer::steer_run` holds the
run table. `plan::plan` works the steer out against the stored run with
nothing written, and builds the driver the result would leave
(`recover::driver_of`): a steer no driver can run is refused before
anything changed. `apply` then stores, under one store lock, the item, the
run's variables, the edits, the cancelled stage runs of an aborted group
with the stop their agents are owed, what each live stage run's agents are
owed, and the audit record. It rebuilds the driver from the store with
`recover::resume_run`, which is the path a restart takes. So a steered run
replays the same after a restart.

**Run edits.** A change to a run's stages is a `RunEdit` appended to the
`run_edits` table (`Store::append_run_edit`), numbered per run:
`InsertStage`, `SwitchPipeline` and `AbortStage {stage, attempt, then}`
from steers, and `AssignRoles {stage, roles, role_prompts}` from archond
itself: when a planner stage of a user pipeline passes, `executor::swarm` reads its committed
swarm plan, checks it (`swarm::parse`, the agent caps) and records the
roles it gives the team stage with `roles_from`, then has `decide` rebuild
the driver from the store. An insert, a switch or an assignment carries
the stages and the prompt texts it adds, so replay never reads the catalog
or the plan. `frozen::thaw` applies the run's edits in
order to its frozen pipeline (`reshape::apply_all`) before
`RunDriver::resume`, and `record_abort` gives the driver each abort. An
inserted stage whose id is taken gets a numbered one (`test-2`), and a
prompt file name that already holds another text becomes
`<id>-steered.md`. An aborted group is never judged: its `on_fail` is
not consulted, `retry` re-enters the stage with the feedback it had,
`skip` and `goto` clear the feedback, and `goto` back gives the stages it
re-runs their full loop budget. A removed stage is `AbortStage` with
attempt 0. It holds for this run; a later run of the item has the stage
again.

**What the live agents are owed.** Aether applies a patched model or effort
at the agent's next turn, not inside the running one: `update_agent`
(`aether-runtime` `commands/update.rs`) writes it to the agent, and a turn
reads the agent's model when it starts. A move within one engine keeps the
session and its history; a move between engines starts the next turn from
Aether's checkpoint of the context. So a model or effort steer is three
steps for the stage's own agent, in this order: `update_agent`, `interrupt`
to end the running turn, then Archon's note that starts the next turn on
the new model and says so. A note, a budget and a deadline need no
interrupt. A steer's note is two steps of its own after these, one to the
stage's agent and one to the agents beneath it, so Archon's notice never
goes under the operator's label; a refused model drops its notice, and the
note still goes. A delegated agent starts with a copy of its parent's absolute
deadline and cap, so a deadline or budget patch on the stage's agent also
raises every live agent beneath it whose own is lower, and never lowers
one: in one `update_agent` with `subtree` when Aether lists the
`subtree_update` feature, otherwise with one `update_agent` per such agent,
keyed `<step key>:<agent>`. Each step is stored in `kv.steer_owed:<stage run>` in the same lock as the steer, with a unique
key that Aether dedupes the message by. A step Aether did not answer stays
owed and the sweep repeats it; a step Aether refuses is dropped with a
progress note on the item, and what the steer stored still applies to the
stage's next agents. A stage run that settled is owed nothing more. A steer
at an operator gate changes what the next stage starts with and leaves the
gate and its question as they are.

**An item with no live run.** The steer changes what the item runs next.
A shape change is kept as the item's stage list in `kv.shape:<item>` (a
`RunEdit` holding the whole list), which `start` and `get_item` apply over
the catalog's pipeline; a switch back to the item's own pipeline forgets
it. An item that already ran cannot change between a team layout and a
single worktree.

**Reviving a failed item.** A stage that fails with `ESCALATE:`, or fails
any other way, ends its run. An `insert_stage` or `switch_pipeline` on the
failed item says how it goes on: `executor::revived(failed_run, edit,
item)` amends the brief with the stage that failed, its error and the
branch the work is on, and the item is queued again as a plain retry is
(§13). Its next run works in the same worktree and on the same branch, with
the failed run's commits, and runs the reshaped stage list from its first
stage. The item keeps its pipeline's name; `kv.shape:<item>` holds what it
runs, and its `pipeline` names the catalog pipeline last switched to. Item
views give that as `switched_to` when it is not the item's own, and `queue
show`, `queue list` and `status` print `<queued> → <switched to>`.

**`update_item` on a running item.** `brief_append` is steered in as a
note. `model_plan` replaces the plan for the agents started from now, and
each live stage run whose slot gets another model or effort is patched as
above. While an item is dispatching both are refused.

**Adoption.** A steer or `update_item` that changes a running item's model
plan replies `ItemSteered` (feature `steer_adoption`): the item, and for each
plan key the whole request changed (the steer, a stage it inserted, a resize
of the stages not started, and the update after it) whether the running
attempt adopts it `now` or from the `next_attempt`. `now` means a live stage
run of that key, not stopped by the same steer, is retuned and Aether took the
update, or its model step is still owed and retried; one Aether refused for
good is `next_attempt`, and a second steer record says so. A refused model is
dropped from its owed step, so a note owed beside it is retried alone. A key
the request put back as it found it is not listed; an update that only
re-sizes the stages not started (new tags, say) lists the keys it changed as
`next_attempt`, in its reply and its history record alike. Every `<stage>.review` and
`<stage>.workers` key is `next_attempt`: the lead's contract and delegation
policy were fixed at spawn, so a kept agent whose reviewers or worker policy
changed is replaced, not resumed (§6.7). The steer record's `what` says the
same, so `archon queue steer`, `queue show` and the MCP tools show it. A client that did not declare `steer_adoption` gets `Item` or
`ItemBudgetsOff` as before.

**Audit.** Every steer is a `SteerRecord {at, by, what, note}` kept with
the item (`kv.steers:<item>`, the newest 100), a progress entry in the
feed (`Steered <item> (<by>): <what>.`), and a line in `archon queue show`
and `get_item`. A steer is no correction: learning blames no model for it
(§19).

### 6.7 One agent through a fix loop

A fix attempt by a cold agent pays for reading the task, the repository and
its own earlier work again. So the agent of a work stage that a later stage
can send back is kept, and its next attempt is the same agent told what to
fix.

`RunDriver::keeps_agent(stage)` holds for a `work` stage with one agent that
some stage names as its `on_fail.goto` and that does not hold the declared
review (a resumed attempt hands in no checked result). Its `SpawnPlan` has
`keep = true`, and the agent is created `long_lived`: Aether leaves it
waiting on its inbox when its task completes. Reviewers and every other
stage are created as before, a fresh agent per attempt.

- **Parked.** When an attempt of a kept agent completes, its deadline is
  moved 7 days out (`PARKED_DAYS`) and it waits. It is a child of the run's
  node, so the node's cancel ends it with the run (§4.5); the node's
  retirement does not wait for it to end a turn. An attempt that ends any
  other way has its agent stopped.
- **Resumed.** The next attempt of the slot, entered with feedback, takes
  the agent over (`resume::takeover`). `update_agent` gives it the stage's
  deadline and, when its creation set a cost cap, a cap of what its earlier
  attempts spent plus the new attempt's grant (`resume::regranted_cap`).
  Archon's note (`send_note`), keyed by the stage run, gives it
  `sections::resume_message`: the findings, and how to hand in. The stage
  run is `running` with the same agent and no task. Notes steered in while
  the agent was parked (`KeptAgent::notes`) follow, each keyed
  `<stage run>:note:<n>`: an operator's as their relayed message, any other
  as Archon's note. The last of them becomes the message the attempt
  settles on, stored in the transaction that marks it `running`
  (`resume::resumed_ok`). A legacy steer marked "(queued before upgrade;
  provenance unknown)" anchors the attempt on what its inbox holds: the
  unmarked text when an earlier archond already sent it as a message under
  its key (`AgentBackend::send_note_unless_message`), else the marked note.
- **Settled.** The agent's task settled with its first attempt, so a
  resumed attempt settles on the turn in which the agent took the message.
  `AgentBackend::resumed_outcome` reads the agent's own events: the
  delivery of the message, the turn that consumed it, and the last thing
  the agent said before going idle (`ports::resumed_reply_outcome`). A
  message starting `FAILED:` fails the attempt; one starting `BLOCKED:` or
  `ESCALATE:` ends the run as from a fresh agent (§8.6); anything else is
  the attempt's summary, with the object of its last fenced `json` block
  as its `structured`. That is how a kept agent of the stage `[pipeline.ship]`
  names hands in a new ship record (§8.7) for its fix, which
  `sections::resume_message` asks of it. A message without a valid record
  gets one more message, keyed `<stage run>:record`, asking for the record
  alone (`resume::recorded`); the attempt then settles on that answer's
  record with the first message's summary, and a second miss fails the
  stage at its gate. The pump checks when the agent's turn ends and the
  sweep checks again, so a missed event only delays it. A resumed attempt
  past its deadline has its agent cancelled and is `timed_out`.
- **Replaced.** A fresh agent takes the attempt, with the findings under
  `## Feedback to address` and the digest of the last attempt (§6.5), when
  the kept one cannot go on: Aether no longer holds it live, Aether refuses
  the deadline or the message, the attempt plans another model or effort
  than the kept agent runs now (a live retune counts), other reviewers or
  another worker delegation policy than the kept agent was created with (a
  policy where it had none counts), the stage is
  re-entered without findings (a steer's `goto`), or the resumed attempt
  was lost to an infrastructure failure. The kept agent
  is stopped before the fresh one is created, so the fresh one has the
  worktree to itself: the agent to stop is stored with the reserved spawn
  (`StoredSpawn.replaces`), and stopping one that already ended is done.

The stage run rows keep this replayable. `stage_runs.aether_agent` is
unique, and a kept agent passes from a finished attempt to the next attempt
of the same slot (`claim_agent`); the finished row still names it in its
data. After a restart a resumed attempt is found running with an agent and
no task, and is read as above. Spend follows the agent to the attempt that
holds it.

A steer for a resumed attempt patches and messages the agent but does not
interrupt it, since the attempt settles on its turn's last word; the
attempt then settles on the turn that took the steer's message.

**An early end.** The lead of a stage that owes the ship record and is not
kept (`SpawnPlan::outlives_task`) is created `long_lived` too, only so that
an early end can be resumed. A completion with no structured result, or
one whose result holds neither `commit` nor `no_change` or sets
`"unfinished": true`, and states no failure, is an early end. The attempt is
recorded `failed` under `run::EARLY_END`, and a run of the same attempt
takes the agent over, told to finish (`premature::continuation_note`). This
spends no retry and stops nothing the lead delegated, so its reviewers'
reads still count. The warm resume goes on with the attempt's review tally
(`rounds::attempt_resumed`): a blocking fail read before the early end still
counts as a round, and still stands against a record that leaves its reviewer
out. The slot gets this once: a second early end, or one the lead cannot be
told of (`Issued::NotResumed`, also when the catalog now refuses the lead's
model), settles as sent and takes the record repair with a fresh agent. An
unresumed lead's whole tree is stopped first (`descendants::owe_unresumed`),
the lead too when it delegated nothing, and the repair waits for that stop.
Aether's answer to the cancel does not mean the lead has ended, so the stop
stays owed until Aether shows the lead itself in a final state
(`descendants::root_still_runs`): no repair shares the worktree with a lead
still running. An
early end whose result said `"unfinished": true` stays unfinished, so its repair
is told to finish the work. Any other end of such a lead ends its agent with
its attempt.

A result that says `"unfinished": true` never passes a gate or ships, whatever
else it holds (`ship::says_unfinished`). The gate's record repair tells the next
agent the work is unfinished and to finish what is left, and a second one fails
the run.

A long-lived lead that ends a turn with its task open, nothing it delegated
still running and no question or gate holding it, waits on an inbox nobody
writes to. On Aether's `agent.waiting` for the inbox alone, Archon reads the
lead again (`waits_on_inbox`) and, only while Aether still shows it waiting on
its inbox alone, reminds it once (`prose_turn`); the next such wait stops the
stage. Before that stop Archon reads the lead's tree (`pulse`) and then, last,
the lead's own wait again: a lead a message made ready meanwhile is not
stopped. A lead that parked before its spawn was bound to its stage is reminded
once bound, at the event log's head. The park event and that check look at a
stage's lead one at a time (`RunTable::park_looks`): whichever comes first
reminds and records the event it acted on, and the other finds the reminder, so
a lead is reminded once and its next park is always a later event. A check
Aether did not answer is made again after 30 seconds. One that finds the
task's result leaves it to settlement, which keeps its own retry; when that
settlement fails on Aether and records no retry, or another settlement of
the stage is still in flight, the check stays owed and reads the task again.
Owed checks live in memory, so start-up recovery owes one to every running
lead bound to a task, from the stage rows of each run it resumes
(`recover::owe_park_checks`). The
stop is marked before its cancel, so the sweep retries a
cancel that failed. The stage fails with an error that starts "The lead ended
its turn without its stage result", and the gate decides the retry.

## 7. Scheduling, caps and budgets

### 7.1 Capacity unit

The unit is **concurrently running stage agents**. A fan-out stage with 3
reviewers occupies 3 slots. A pipeline run between stages occupies 0 slots.
The orchestrator is not counted, and neither are the agents it delegates to
(§4.4): no cap bounds them, though their spend counts toward the budgets.

### 7.2 Caps (`Caps`)

| Cap | Meaning | 0 means |
| --- | --- | --- |
| `max_parallel_agents` | Global running stage agents. | unlimited |
| `max_per_repo` | Running stage agents per repository (repo config may lower it). | unlimited |
| `max_per_pipeline[name]` | Running stage agents per pipeline. | unlimited |
| `max_active_runs` | Non-terminal pipeline runs (bounds worktrees and disk). | unlimited |
| `budget_usd_per_item` | Default item budget (the item's own `budget_usd` wins). | unlimited |
| `budget_usd_daily` | Spend in the local calendar day. | unlimited |
| `budget_usd_total` | Lifetime spend recorded in this store. | unlimited |
| `budgets_enabled` | Master switch for every dollar budget (default `true`). | n/a |

**Turning budgets off.** `[limits] budgets_enabled = false` (or
`archon queue caps --budgets off`, saved across daemon restarts) stops enforcing
every dollar budget at once; the default is unchanged. Off means: an item's own
or default `budget_usd` is never checked, so neither "budget used up" nor
"cannot enforce the item's dollar budget" (usage without a dollar cost) fails a
run; no `cost_budget` is sent to Aether for new or resumed stage agents; the
daily and total budgets hold no admission; and the distillation daily
reservation (`distill_daily_budget_usd`) does not limit new errands, though 0
still disables them (one errand per repository still runs at a time). Spend is still recorded and
reported by `cost_report`, `status` and each item. Agents already created with
an Aether `cost_budget` keep it until they end, and `steer_item` can still
move it. `enqueue`, `update_item` and
`steer_item` still accept `budget_usd`; the reply is `ItemBudgetsOff` (protocol
9) and says the budget is stored but not enforced. `archon status` and
`queue_status` show `budgets: off`. The CLI also warns that this persists and
names `archon queue caps --budgets on` to re-enable enforcement.

`archon queue caps` saves its changes in the global settings overlay (§18.2).
They survive daemon restarts and override `[limits]` until changed again or
`archon settings --reset` clears all global overrides.

### 7.3 Dispatch (`archon_queue::plan_dispatch`)

A pure function. It takes a `DispatchSnapshot` (queued items with their
dependency states, active runs with pending spawns, running agent counts per
repo and pipeline, pause state, spend) plus `Caps`, and returns a
`DispatchPlan`:

1. Pending spawns of **already running** runs come first, in item priority
   order and then by item age. Finishing work beats starting work. One
   waiting for provider quota (`PendingSpawn.quota_hold`) takes no slot.
2. Then queued items whose dependencies all `succeeded`, ordered by `priority`
   descending and then by `created_at`, skipping paused repos and pipelines.
3. A spawn is admitted only if the global, repo and pipeline caps all have a
   free slot. A fan-out stage may start partially and fill later. A team
   stage (a gang: `PendingSpawn.gang`, `QueuedCandidate.gang`) is admitted
   whole or not at all. A gang that does not fit holds the caps too full
   for it (`GangWaits`): later spawns and items under any of them are not
   admitted this pass, so a stream of smaller work cannot starve it, while
   work under other caps still flows. A gang bigger than its effective
   cap (`effective_agent_cap`: the smallest non-zero of the global, the
   repository's and the pipeline's) can never fit and holds nothing back.
4. Nothing is admitted while global pause is on, while the disk hold is on
   (below), or while daily or total spend has reached its budget. Hitting a
   budget posts one `Blocker` to the feed and a `budget` trigger. The holds
   are checked in that order, and `held_by` names the first that applies
   (`GlobalPause`, `LowDisk`, `HostLoad`, `TotalBudget`, `DailyBudget`).

**Host-load hold.** With `limits.max_load_per_cpu` or
`limits.min_available_memory_gb` set (both off by default), each admission
pass reads `/proc/loadavg` (1-minute load divided by the CPU count) and
`MemAvailable` from `/proc/meminfo`. Load above its limit, or memory below
its limit, holds all new work (`Hold::HostLoad`, after `LowDisk`); running
agents are never touched. A held resource resumes only when load is below 90%
of its limit and memory is above 110% of it, so dispatch does not flap. A
failed read is logged and shown in `archon status`, and the hold stays as it
was; a platform without `/proc` does not hold, and status says so.

**Carrying out a plan.** Independent work runs in parallel lanes
(`executor::lanes`, at most 8 at once), and each lane runs its work in
order. Starts are laned by repository, because `git worktree add` writes
the repository's worktree list, and so are ships, so that one repository's
remote and GitHub see one push or pull request at a time. Ships of different
repositories share archond's shadow git directory (§13.4), whose making and
sealing are serialised. Spawns are laned by pipeline run, because a run's
first spawn creates its Aether run node. So one slow Aether call or
`git push` holds back only its own lane.

**Derived waiting reasons.** `dispatch::waiting_reasons` calls the same pure
planner and uses its admissions to distinguish `capacity` from `next_in_line`.
It shares slice-pause and global-hold predicates with dispatch, accounting for
pending spawns, team fairness and slots reserved for higher-priority/older work.
The daemon builds the complete snapshot through `dispatcher::read_snapshot`,
using the dispatcher's repository prefetch and run-table/store lock order. A
read reserves no slots, checks no disk and changes no persistent state.

`ItemSummary` and `ItemDetail` add optional `waiting_reason` with a stable
snake-case `code`, `message` and one `next_action`; stored `QueueItem` is
unchanged. `DaemonStatus.waiting_items` contains queued, blocked and currently
operator-waiting summaries. MCP `list_queue` requests summaries (item fields
remain flattened); `get_item` uses detail. Both expose reasons in text and
structured content. CLI list is short, detail includes the explanation, and
status puts waiting rows before the daemon summary.

An otherwise `next_in_line` item uses `aether_disconnected` while Aether
is unreachable, with `archon doctor` as its next action.

Explanation precedence: `operator_gate`, `dependency_failed`,
`dependency_waiting`, `global_pause`, `low_disk`, `host_load`, `total_budget`, `daily_budget`,
`repo_pause`, `pipeline_pause`, `capacity`, `next_in_line`. A blocked item with
no unmet dependencies uses `blocked` and points to its recorded detail; retry
of a failed/cancelled dependency normally requeues eligible blocked dependents
(§7.4). Dependency explanations name the first relevant dependency in the
item's dependency order. Answered/withdrawn gates, advisory questions, old
runs and terminal items do not imply a wait. If the queue or dependencies
change between the admission snapshot and item read, a new queued item
missing from the snapshot has no waiting reason in that reply. Dependencies
that change during explanation still return a retryable `unavailable` error.
A team constrained by agent caps gets actions for every cap below its required
team size, including ties.

**Disk hold.** Every dispatch pass, and once before recovery, `archond`
reads the free space (`statvfs`, the bytes an unprivileged process may
write) of the filesystems holding the data dir and the worktree root, and
keeps the lower. The planner sees the result as `DispatchSnapshot.low_disk`.
Two things turn the hold on:

- Low space: less than `limits.min_free_gb` (default 10 GiB) free. It
  ends as soon as that much is free again. `min_free_gb = 0` turns this off.
- A failure on a full disk: a stage agent that failed with one, a
  `create_agent` refused with one, or Archon's own store (§16). It holds for
  at least 5 minutes, and until `min_free_gb`, and at least 1 GiB, is free,
  even with the low-space hold off.

While the hold is on, no item starts and no stage agent of a live run is
issued, not even a reserved replacement or one recovery would re-issue.
Those stay `spawning` and are issued by the first sweep after the hold
ends. The spawns of a finished run are still issued, so a run cancelled
during the hold stops its agents and retires at once: a never-sent spawn
settles `cancelled` without reaching Aether, and one that may already have
reached Aether is sent again under its key, and the agent it finds is
cancelled. During a disk-full hold only the never-sent ones are issued: the
others wait for the hold to end like the rest, since sending them to a
full disk would only fail again. The trade-off is that an agent whose
`create_agent` reply was lost may keep running until the disk-full hold
ends. A low-space hold alone is no such failure, so it keeps them issued
and such an agent is cancelled at once. Running agents finish. Each hold
posts one `Blocker` naming the free space, the path, the cause and
`archon gc` (`kv.dispatch_disk_hold`: `low`, `full`, `full_again` or empty).
A disk-full failure that joins a low-space hold posts one more, since it is
news. The end of the hold posts a `System` line. A hold that starts on a
disk-full failure with the same cause as the one last announced, with no
agent created since, is `full_again`: it posts neither, so a disk that stays
full is announced once. The cause is whose disk it was (Archon's store, or
Aether and its agents) and which write failed (SQLite's or another), not the
exact text, which may change from one failure to the next. Low space is
always news: a `full_again` hold whose free space drops below
`limits.min_free_gb` posts one `Blocker` naming both causes, and its end
posts the `System` line. A failed read of the free space leaves the hold as
it was, logs a warning, and shows in `archon status`. `archon status`
(`disk:`), `queue_status` and `archon doctor` show the free space and the
hold. With `worktrees.auto_gc` on, a dispatch pass that finds the hold on
first runs a worktree gc pass (§13.2), at most every 5 minutes, then reads
the free space again, so the space finished runs hold comes back before
anything waits for it. The pass stops after 30 seconds so it does not hold
the dispatch pass up; the worktree it was collecting is finished off the
dispatcher, which that sweep pokes as it ends, and a later pass goes on.

**Engine-login hold.** A stage agent that fails as infrastructure on its
engine's login (§6.3) holds that engine, daemon-wide, and posts one
`Blocker` naming the engine, when the outage started, what reported it and the fix
(for Claude Code, `claude /login` or Aether's long-lived token file). A
stage task Aether fails with the kind `provider_auth` in its `structured`
detail, or (from an older Aether) with "Failed to authenticate" in its error,
is such a failure, unless the stage wrote it with `BLOCKED:` or `ESCALATE:`.
So is a stage agent or the orchestrator that Aether suspends on its login
(`agent.blocked` with `credentials` or `provider_auth`), whose stage keeps
running while Aether waits, and an orchestrator whose turn failed so: its
revivals go on, and the outage's `Blocker` replaces the one a failing streak
posts. So is an orchestrator wake, restart or new generation that Aether
refuses on the login, under any error code: the revival stops there, never
restarting or replacing the orchestrator on the same refused login. A new
generation's refusal, on any path that creates one, holds the engine of the
model it was made on, which may not be the dead agent's. One outage posts one `Blocker`, however many agents hit it, and a
reminder every two hours while it lasts. While it holds, no
never-sent spawn on that engine is issued: the failed stage's replacement,
which wakes the same agent, and every fresh stage on it stay `spawning`.
Spawns that may already have reached Aether, those of finished runs, and
every other engine's go on. Each dispatch pass probes a held engine whose
probe is due through Aether's `auth_status`, first a minute after the hold
starts, then waiting twice as long each time up to 5 minutes; a probe
Aether does not answer within 10 s counts as failed. Once one finds the
engine logged in, the spawns that waited get their stored deadline moved by
the time they waited (and the woken agent is told the new one), the hold
lifts with one `Outcome` saying how long the engine was out, and the sweep that follows wakes each agent
once with Aether's `wake_agent`; one Aether refuses gets a fresh agent. A
hold that starts again within 10 minutes of a lift (the probe found the
login, yet the woken agents failed on it again, as in a provider-side
outage) is a relapse: it keeps the longer wait and the outage's start and
reminder clock, and posts no new `Blocker`; its lift posts an `Outcome`
counted from the outage's start. A slot's agent is woken so without limit,
paced by the probes, and also after a deadline wake: the item waits, never
fails. An engine's error text may hold a secret, so it is classified in
memory and never shown or logged: alerts, logs, `status` and retry notes
carry only fixed words (the cause, `provider_auth`, a model error class
such as `RateLimit:`, a full disk or `unclassified`), which still say what
retry the failure takes. A streak's or refresh's owed alert is written with
its record as told, only while that record is still the latest.
`archon status` and
`queue_status` show each held engine. The holds are kept in
`kv.engine_login_holds`, so a restart holds the same engines again, with no
new `Blocker`, and probes them a minute later.

The daemon re-plans on: enqueue, update, cancel and retry of an item, a
stage settled, a gate answered, a run finished, an agent's turn or life
ended (§6.3), caps or pause changed, a gc mark gone, a (re)connect to
Aether, and new spend while a total or daily budget is set. Each of these
pokes the dispatcher itself, so the `dispatcher.tick_secs` (default 15)
timer is a net and not a clock: nothing in the path from enqueue to shipped
waits for it. What it does carry is time-based: the hang guard, item
deadlines, the retry of a `create_agent` Aether refused as unavailable, and
the grace periods of §6.3.

Spend changes a plan only by reaching `budget_usd_total` or
`budget_usd_daily` (`admission_hold`), so with neither set a usage update is
recorded, checked against its item's budget at once in the fleet pump
(§5.3), and wakes no pass: a pass per usage update of every running agent
bought nothing.

Enqueue and retry refuse an item whose pipeline has a team stage with more
roles than `effective_agent_cap` allows for the item's repository and
pipeline under the caps in force, naming the stage, its role count and the
cap: admitted whole, it would wait forever.

The snapshot needs each queued item's first-stage fan-out and each
repository's `max_per_repo`. A pass reads the config of every repository
with a queued or running item, and the pipeline catalog of every repository
with a queued item (and of items without one), once each and off the async
workers, before it takes the run table. Candidates then share those reads.

### 7.4 Model policy

`[models] allow = ["claude-code/claude-opus-5-5"]` (empty means any model
Aether lists) and `deny = [...]`. A repo config may only **narrow** the
allowlist: the effective list is the intersection. The policy is enforced in
five places:

1. `enqueue`, `update_item` and `retry_item` validate every `ModelChoice` in
   the plan. The error lists the allowed models.
2. `AgentBackend::spawn` re-checks before calling Aether, so a plan persisted
   under an older policy is refused. The item fails with a policy error and a
   `Blocker`.
3. At startup the orchestrator's own model must pass the policy, or `archond`
   refuses to start the orchestrator and reports why.
4. Watchdog: an `agent.created` event under any Archon-owned agent (at any
   depth below a stage agent or the orchestrator, §4.6) whose model or effort
   violates the policy gets `cancel` plus a `Blocker` and a
   `policy_violation` trigger. Below a stage agent the policy is the item's
   repository's effective one. Below the orchestrator it is the global one
   narrowed by each repository whose mirror the helper's scope reads
   (`mirror::reach`): a `workspace_root` or allowed path inside
   `repos/<name>`, or in a git worktree of it, which is what an isolated
   child of a mirror gets, reads that mirror; one that holds the mirrors
   directory reads them all, as does a scope that names no directory or an
   agent Aether no longer knows. So a helper answers to the repository it
   was pointed at, not to the intersection of every repository's policy. A
   helper whose scope leads into a registered repository or the worktrees
   root is cancelled the same way (§4.4).
5. Depth: the watchdog records how many delegations each child is below
   its stage agent or the orchestrator, and cancels one deeper than
   `[limits] max_delegation_depth` (2: two down) with the same `Blocker`
   and trigger. A delegating stage agent's contract states the configured
   depth (§8.6); at 2, its child may delegate once more.

Effort is capped at `x_high` by default. Set global `[models] max_effort` to
`max` explicitly to allow it; a repository may only narrow the cap.

The orchestrator chooses independently for each stage, following operator
provider preferences and exact model requests first. Pipeline nudges are
advice, not routing rules. Its prompt asks what reasoning and ambiguity remain,
what a wrong result would break and how tests or review would catch it, and
which available model and effort are the cheapest plausible choices. With
`[models] effort_sizing` (on unless the global config sets it `false`) one
effort rubric (`archon_core::model::EFFORT_RUBRIC`) sizes every effort Archon
asks an agent to choose, word for word in the orchestrator prompt and in every
stage contract that may delegate: `low` for lookups, listing, formatting and
mechanical edits, never a review; `medium` for routine changes and reviews of
ordinary, small or trivial diffs; `high` for non-trivial design, risky diffs
and reviews of shared code;
`x_high` for hard reasoning, such as root-causing a regression, concurrency or
security analysis, or a fix that failed twice. Take the cheapest that fits.
With it off (1.6.3's rules), the highest effort (`x_high`) is for a reasoning
problem the orchestrator can name that inspecting the work left unresolved;
that the operator prefers strong models is not one. Each spawn records which
rule its contract was rendered with (`effort_contract`) and the reviewers it
named (`issued_reviewers`), and the watchdog holds a lead's reviewers to that
record, never to the config in force or the item's plan as edited since. A
resumed or woken lead is held to the spawn that created its agent, found
through its run's stage runs. A spawn stored by 1.6.3 is read by its own
reviewer and delegation rule lines, never text its contract quotes, for its
rule and the reviewers it named; one that tells nothing holds no reviewer to
a floor or a plan's models, only to the model policy.
Reviewers need independent discovery: another provider at the same tier counts, and several fast-tier reviewers, or a fast-tier team checked by
one stronger-tier judge at low effort, can beat one balanced reviewer for far
less. A failed stage prompts reconsideration through `retry_item`'s
`model_plan`. The daemon validates policy and never replaces a choice the
orchestrator made. It never ranks models itself; it resolves tiers from
Aether's catalog data.

**Tiers.** Aether's `list_models` gives each model a tier, `fast`, `balanced`,
`strong` or `frontier` (or none); it is the only place that maps model names
to tiers, so a new release needs no Archon change. `strongest` is accepted
everywhere as the legacy spelling of `strong`. A `model_plan` entry is an exact
pin `{model, effort}`, unchanged, or `{tier, effort}` with an optional
`provider`. Archon resolves a tier against the connected models within the
item's model policy (`model_tier::ModelCatalog::resolve`): on `provider` when
given, else on the item's routed provider (below), else on the orchestrator's
provider first, then any other; within that
provider the highest tier at or below the one asked for, Aether's default model
first, then catalog order. A provider without the tier falls back downward
(Codex `frontier` resolves to `strong`). Nothing at or below it refuses the
request, naming the tiers there are. The tier is resolved at enqueue and again
when the run starts, from Aether's catalog as it is then; the resolved model,
the tier asked for and any fallback are stored on the plan and on every attempt
(`ModelChoice.tier`), and `get_item` shows both. The daemon caches the catalog
for five minutes. While Aether lists no configured model, a tier cannot be
resolved: an enqueue asking for one is refused with the outage named, an
exact pin is stored with its catalog check deferred, and dispatch holds the
item with `model_catalog_unavailable` until a read succeeds.

**Provider weights.** With `[models] provider_weights` set (a repository's
entries and default override the global ones), each item is routed to one provider
(`provider_route`): eligible are providers with a positive weight, a table
entry or `default_provider_weight`, whose best allowed model is at or above the
floor, the tier asked for or the stage's lower `min_tier`. The pick is a
weighted draw from a hash of the item id, so it is deterministic; it is stored
on the item (`QueueItem.routed_provider`) at enqueue, retry and dispatch, and a
held provider is kept while it stays eligible. With no eligible provider the
choice is refused rather than sent below the floor or to a provider weighted 0;
a stage default then falls back as it does for any unresolved tier. Exact pins and named
providers are never rerouted.

**Opt-in providers.** `archon_core::opt_in` marks `antigravity` opt-in: its
models are tier candidates (`ModelCatalog::tier_candidates`), learned-routing
evidence, worker, reviewer, judge and distillation picks only when `[models]
allow` names the model (a named provider alone is not enough, since internal
callers name providers); a secondary route (agy's Claude or GPT models) also
when the vendor's own provider lists no tiered model. Aether leaves them
untiered, so `ModelCatalog::new` places them (`opt_in::placed_tier`). An
unnamed opt-in provider weighs at most 1, and resolution without a preferred
provider tries it last.

**Quota headroom.** With weights set, the daemon reads `headroom` from Aether's
`providers` reply at most every 30 seconds (`quota::QuotaCache`; trusted for 10
minutes) and scores each provider weight × headroom (`archon_core::quota`). A
window's headroom is `((remaining − reserve) / seconds to reset) ÷ (100 /
window length)`, clamped to [0, 2]; a provider's is its lowest. The reserve is
`[models] reserve_percent`: `orchestrator` on the orchestrator's provider,
`interactive` on `interactive_providers`, the larger where both apply. A missing
or stale report, or one whose window has reset since, leaves the plain weight,
so an older aetherd routes exactly as without quota; Aether has no refresh
command, so a stale report is waited out. An item keeps its routed provider
while its headroom is above 0. At 0, a dispatch moves it to the best-scoring
provider meeting each floor (`tiers_at_dispatch`), and a running item's
fresh tier-only stages move as they are reserved (`quota::reroute_spawns`),
its stored plan following; both record why in `QueueItem.provider_switch`.
A running item's stage whose every eligible provider is at 0 stays pending,
noted there too, and is reserved once one resets. Each admission snapshot
marks such pending spawns (`quota::spawn_hold`) and queued items with such a
stage (`quota::item_hold`); the planner gives them no slot, under
`Hold::ProviderQuota`, so other work takes the capacity and they start once
a window resets. `status` and `queue_status` show each provider's headroom,
reserve and next reset.

**Stages the plan leaves out.** A `model_plan` is optional, whole or per
stage, so an enqueue that has nothing to say about a model says nothing.
`knobs::fill_plan` completes the plan before it is stored, in this order:

1. what `learned::default_plan` holds for the repository, pipeline and
   stage;
2. `knobs::default_choice`: a model of the pipeline's `[nudges] tier`,
   resolved as above but never above `[models] max_default_tier` (`strong`
   unless the operator raises it, so no default picks `frontier` on its
   own); else the orchestrator's own model when the item's policy permits
   it; else a `balanced` model, or the first model the policy allows. Its
   effort is the one the tier suggests (`fast` low, `balanced` or none
   medium, `strong` or `frontier` high), lowered to `max_effort` where that
   caps it. Learned defaults keep to the same ceiling;
3. for a stage a knob inserted (§18.1), the first choice of the pipeline's
   first stage.

The filled plan passes the same policy check as a chosen one, and the item
stores it whole, so a run never depends on what the defaults are later. A
policy that allows no model leaves nothing to default to, and the enqueue
is refused naming the stage that has no choice.

**Effort.** Each stage declares a default `effort` (`medium` unless the pipeline
says more). A `model_plan` entry that omits `effort` gets it. An effort above
the default needs a `model_reasons` entry for the stage in the same request,
or `enqueue`, `update_item`, `retry_item` and `steer_item` refuse it naming
the stage and its default; a lower one needs none. `steer_item` takes the
reason from the item's recorded `model_reasons`. `get_item` marks each choice
above its default. Plans the daemon fills (learned, tier) are not asked for
reasons. A stronger tier at lower effort often beats a weaker one at max
effort: effort buys deliberation, not capability, so raise it on a weaker tier
only for long, well-specified, test-verifiable work. `model_evidence` groups by
`(stage, model, effort)` and by `(stage, tier, effort)` for comparing; a tier
row pools the models that served it (the tier an attempt recorded, else
Aether's tier for its model now), so evidence survives a model replaced within
its tier.

**Effort sizer.** With `[models] effort_sizing` on, every effort a plan does
not name is sized (lowered only, unless `sizer_max_effort` is set) by the daemon (`archon_core::effort_sizing`, pure functions
over what the item records). `classify` gives the item a risk class,
`mechanical`, `ordinary`, `elevated` or `critical`. A strict review or an
explicit risk tag can raise the class. Risk and scope words and diff size
are stored cues for inspection. `size_effort` maps the class to an effort from the stage's own declared default (`low` for
mechanical work, the default otherwise; with `sizer_max_effort` set, at least
`high` for elevated and `x_high` for critical), within the policy's
`max_effort` and that setting, never above the stage default when it is unset. `x_high` is
planned only for the providers that run it (`claude-code`, `codex`). The
precedence is pin and non-default efforts kept, then cap, class, stage default; it is decided
in one function, `plan_origin::sizing::decide`, which is where an escalation
would enter between the pin and the class.

The decision is frozen in the stored plan. Every plan writer ends in
`daemon::sizing::finish`, which reads the switch and the caps in one place:
`PlanWriter::finish` records each key it wrote with that key's own stage
facts, carried keys keep the record they have, and `QueueItem::settle_sizing`
decides the recorded keys from the item's own stored fields where the store
writes the item, so a refresh, a restack fix and an initiative member are
each sized as the item they are stored as. The record (`effort_sizing` beside
`model_plan` and `model_origins`) holds the class, its signals and, per key,
the stage facts, the cap and one reason per entry; a sized effort's origin
has the source `sizer`. A retry carries the record; only a steer or an update
that changes the title, brief, tags or review level sizes again, and only the
stages not yet started (`QueueItem::resize_unstarted`). Recovery, the
watchdog, the dispatcher and replayed spawns read the stored plan and size
nothing. A writer that carries a sized effort above the cap in force lowers
it and records why; dispatch does the same against the policy's cap alone; a
pinned effort above the policy's cap is refused. Each attempt stores its
`risk_class`, `effort_source` and `effort_reasons`, and `model_evidence`
groups attempts by class and source for display; routing reads neither.

**Workers.** Every stage takes the key `<stage>.workers` in `model_plan` and
`model_reasons`: up to four `{model|tier, effort}` choices for the workers its
lead delegates to, else the pipeline's `[pipeline.workers]` default (`adaptive`
declares balanced tier, medium effort, at most 4 at once); none in a user
pipeline that sets `alone = true`, whatever the key names. Archon
sends it with the lead's `create_agent` as Aether's `config.delegation_policy`,
exempting role `reviewer` and naming the reviewer models the contract names
in `exempt_models`, so Aether's
`delegate` refuses a worker outside it rather than letting the lead clone its
own model. The delegation watchdog (§7.4) holds a reviewer of a lead whose
item names no `<stage>.review` to those `exempt_models`, cancelling one on
any other model as it spawns. `get_item` shows each delegating stage's policy.

**Reviewers.** A pipeline with a declared review (§8.2) takes the key
`<stage>.review` in `model_plan` and `model_reasons`, with at most as many
`{model, effort}` entries as the strict level has reviewers (taken in turn).
The stage contract tells the lead to delegate reviewers with role `reviewer` on
those models, each effort a floor and the model policy's `max_effort` the
only ceiling: the delegation watchdog (§7.4) cancels a child with such a role
on another model or below its model's effort as it spawns, before it does
any work, and the contract states the floor so the lead delegates at it, when
the lead was issued 1.6.3's rule (`effort_sizing = false`). Under the rubric,
the default, each effort is instead the default for its reviewer, kept where the rubric leaves the diff open. Otherwise the rubric
decides the review's level (`medium` for an ordinary, small or trivial diff,
`high` for a risky diff or shared code, `x_high` for concurrency
or security analysis), and the lead states the reason in one line in its result,
lower or higher; the watchdog then cancels only a reviewer on another model. This check relies on the lead using
the required reviewer role; children with other roles follow the general model
policy. The role matches `reviewer` exactly (case-insensitively); unless
effort sizing is on, a reviewer with missing or unrecognised effort is refused. If Aether no longer has the
child when the watchdog reads it, only its event model can be checked: its role
and effort are unavailable. With no such key the contract names the models the
item's effective policy allows, as it stands when the lead spawns, other than the
lead's, or the lead's own when the policy allows no other, and the watchdog holds
reviewers only to the model policy. The `[review]` profile's contract asks such
reviewers for at least medium effort, and at least high when the lead rates the
change's risk medium or high, within the policy's `max_effort`. With effort
sizing on it names its `default_effort` (default `medium`)
as such a reviewer's default, sized to the diff the same way. No contract
names a reviewer effort below `medium` (`REVIEWER_EFFORT_FLOOR`): a planned or
configured `low` is raised, whatever the lead's own effort, and only a policy
`max_effort` of `low` lowers it.

A reviewer plan no stage can use is refused before a run is spent on it
(`PipelineSpec::check_reviewer_plan`). `enqueue` and `update_item` refuse a
`<stage>.review` key they name when the pipeline declares no review, when
another stage holds it, or when the item's review level has its stage delegate
no reviewers (level `none`). `enqueue`, `update_item` (one that
leaves the plan as it is included), `steer_item` (a live note included) and
dispatch also refuse a stored or named reviewer whose model the item's policy
denies or whose effort is over its `max_effort`; a new plan that replaces it is
taken. A live `update_item` checks a reviewer key it names at the item's review
level, which a steer that removed the review's holder lowered, and refuses
a `<stage>.review` key for a stage a steer removed even when other gated
stages keep the level. A reviewer whose
model or tier does not resolve in the catalog is refused naming its key and slot. Under 1.6.3's rule a planned
effort is the reviewer's floor, so a floor over the cap is refused too. The
error names the key, the reviewer's number, its model and effort, and the
policy rule it breaks. A stored key whose stage has since stopped delegating
reviewers (a steer lowered the level) is left alone: no reviewer is started
from it. Dispatch fails the item with the same message when the policy changed
after it was queued.

**Stage timeouts (deprecated).** `enqueue`, `update_item` and `steer_item` take
`stage_timeouts`, a `{"<stage-id>": minutes}` map for the item, within
`[limits] max_stage_timeout_minutes` (default 1440). It records each stage's
expected minutes in place of the pipeline's `timeout_minutes` and stops nothing:
the hang guard (§6.3) does. Updates and steers merge the map; `get_item` shows
it. `steer_item`'s `extend_minutes` is retired and refused with why.

**Item deadline.** `enqueue` and `update_item` take `deadline`, an RFC 3339 time
ahead: the caller's wall limit for the whole item (`archon queue add --deadline`,
or `--timeout 4h` resolved once at enqueue). It is the only
deadline a stage agent gets, frozen when it is reserved: the one Aether
enforces, the sweep warns against and the contract names. Nothing moves a stage
deadline past it: a deadline wake, a hold and a delayed retry are all capped
at it. A stage that would start at or after it is not spawned:
it fails `item deadline passed`, and the item with it. Only `update_item` changes
the deadline, from the next stage spawned.

`model_evidence` (`archon model-evidence`) computes observations on demand from
existing stage runs and the spend ledger, with optional repo, pipeline, stage
and `since` filters. `since` accepts the same local day syntax as `cost_report`,
but defaults to 30 days including today; attempts are selected by start day.
Each fan-out slot counts as an attempt. Groups are `(stage id, model, effort)`,
sorted by stage then median completed cost, with model/effort tie breakers and
uncompleted groups last within a stage. Each line shows attempts, completed
attempts, median and nearest-rank p90 cost per completed attempt, median minutes
of completed attempts with finish times, and review/test recorded verdict pass
share (unknown verdicts do not pass). A review-only run's lead counts as a
verdict stage once it is spawned as one (`only_reviews`); its attempts from
before stay out of the share. A pass its own findings dispute
(`verdict_note = disputed_pass`) is shown as `disputed=` and left out of the
share: a format clash, not a fail of the model. An unknown verdict stored
before notes is read again from its stored result, a lead's by its review record. Costs are API-equivalent totals from the
latest agent ledger totals, whatever the budgets count, falling back to stored stage cost when there is
no ledger row. Completed n below five is marked as a small sample. Output is
limited to 60 groups and states the omitted count. This evidence recommends
nothing and introduces no persistent cache, background job, price list or storage table.
Each model row also shows first-attempt stage success (recorded review/test verdicts
for verdict stages, successful completion for work), and recorded review findings.
Rates are not controlled for task difficulty. Later items in the same window count
as observed fix-ups when they target the same PR or branch, or depend on the item
and were queued after its failed review. Linked items titled Revert or tagged
`revert` count as reverts instead. Counts are unknown when no link establishes the
signal; they cannot account for unlinked work. Links use recorded item, PR and
branch identities. An ordinary dependency alone does not imply a fix-up; it can
link an explicitly titled or tagged revert. Review-only items are excluded.
A linked item is credited to each recorded work group of its owner. Cancelled and
timed-out first attempts and attempts with unknown legacy kinds are unscored.
Stage kinds come from the run's frozen pipeline spec when it is still available,
otherwise from the current catalog. If neither definition resolves (including an
unregistered repository), the kind is unknown: attempts, cost and minutes still
count, but verdicts do not contribute to the pass share. Finished runs normally
discard their frozen specs, so changed current definitions can affect their
classification. Lookups are cached per run and per `(repo, pipeline)` within the
request, with no store lock held across file reads; store failures still propagate.

## 8. Pipelines

### 8.1 Discovery and precedence

Pipelines are discovered from three places, with later sources replacing
earlier ones **by name, as a whole directory**:

1. Built-in: `pipelines/<name>/` in this repository, compiled into the binary
   with `include_str!` through `archon_pipeline::builtin::FILES`.
2. User: `$ARCHON_CONFIG_DIR|~/.config/archon/pipelines/<name>/`.
3. Repository: `<repo>/.archon/pipelines/<name>/`. Only visible to items in
   that repo.

A directory is a pipeline if it contains a `pipeline.toml` entry of any
kind; one that cannot be read (dangling symlink, directory, no permission) is
a broken pipeline, not a missing one. A pipeline that fails to parse or
validate is excluded from the catalog and reported (with path and reason) by
`list_pipelines` and `archon pipelines check`. A broken user override never
silently falls back to the built-in pipeline of the same name. That name
becomes unavailable until the file is fixed. Adding a pipeline is purely a
matter of dropping in a directory. The catalog is re-read at every
`enqueue`, which is cheap.

### 8.2 `pipeline.toml` schema

```toml
[pipeline]
name = "triple-review"               # must equal the directory name
description = "Implement, test, three independent reviews; archond ships"
version = 1                          # schema version; only 1 exists
workspace = "worktree"               # worktree | repo-readonly | scratch
requires_repo = true                 # false: repo optional (e.g. ask)

# [pipeline.review]                  # optional: one work stage holds the review (below)
# level = "standard"                 # none | standard | strict: what an item gets unless it asks
# stage = "build"                    # a work stage

[pipeline.ship]                      # optional: archond ships, no agent does (§8.7)
stage = "implement"                  # the stage whose result names the commits to ship

[nudges]                             # advice to the orchestrator; never enforced
tier = "strong"                      # fast | balanced | strong | frontier
independent_reviewers = true         # prefer distinct models/vendors for fan-out
notes = "Security-sensitive changes land here."

[[stage]]
id = "implement"                     # [a-z0-9-]+, unique
kind = "work"                        # propose | work | team | review | test | ship | report
prompt = "implement.md"              # file in this directory
fan_out = 1                          # >1 only for review/test/report kinds; a team's is len(roles)
gate = "none"                        # none | all_pass | majority | any
allow_delegation = false             # true lets the stage agent delegate under tools = guarded too (§18.4)
nudge = "Needs strong coding ability."

[[stage]]
id = "review"
kind = "review"
prompt = "review.md"
fan_out = 3
gate = "all_pass"
nudge = "Prefer the strong tier; reviewers independent of the implementer."
on_fail = { goto = "implement", max_loops = 3 }

[[stage]]
id = "build"
kind = "team"                        # one agent and worktree per role (§13.1)
prompt = "build.md"
roles = ["api", "ui"]                # 2 to 8, unique across the pipeline
role_prompts = { ui = "Own the CSS." }   # optional, appended per role
```

A `test` stage with one agent may set `scenarios = "strict"` (default
`lenient`): see step 2 of §6.4.

Validation rules (load-time errors):

- `name` equals the directory name.
- There are 1 to 32 stages. Stage ids are unique and each `prompt` file
  exists inside the pipeline directory (symlinks may not lead out of it).
- `goto` names an **earlier** stage, and `max_loops` is at most 10.
  `on_fail.when = "environment_finding"`, on a gated stage that is no team,
  limits the loop to a verdict read as `fail` with an environment finding
  (§6.4).
- `timeout_minutes` (deprecated) is between 1 and 43200 (30 days). It
  still parses but sets no deadline: the hang guard (§6.3) stops a stage.
- `fan_out` is between 1 and 16. A value above 1 is refused for `work` and
  `ship` stages, because they would write to one worktree concurrently.
- Gated stages must be of kind `review`, `test` or `report`, and `review`
  and `test` stages must be gated: with `gate = "none"` their verdict would
  be ignored.
- `propose` and `report` stages need `workspace = "worktree"` or
  `"scratch"`, because they write `.archon/reports/` into the workspace.
- At most one `ship` stage, and it must be last.
- At most one `propose` stage, and it must be first.
- A `team` stage has 2 to 8 `roles`, each 1 to 32 of `[a-z0-9-]` without
  `--`, starting and ending alphanumeric, unique across the pipeline.
  `fan_out` is omitted or equals the number of roles, `role_prompts` names
  only listed roles, there is no gate, and the pipeline uses
  `workspace = "worktree"`. `roles` and `role_prompts` are refused on other
  kinds.
- Every template placeholder in a prompt is known (§8.4), and `team.*`
  appears only in a team stage's prompt.
- `[pipeline.review]`, when present, names a `work` stage and a `level` of
  `none`, `standard` or `strict`; unknown keys are refused.
- `[pipeline.ship]`, when present, needs `workspace = "worktree"` and no
  `ship` stage. Its `stage` is a `work`, `review` or `test` stage with one
  agent, and no `work` or `team` stage follows it; unknown keys are refused.

**A declared review.** A pipeline's review level is otherwise derived from
its gates, not its reviewer count: gated review and test stages are
`strict`, either one alone `standard`, neither `none`
(`archon_pipeline::autonomy::review_level`, §18.1). A pipeline whose review happens inside a work stage, by
agents that stage's agent delegates to, has no gate to derive it from, so
it declares the stage that holds the review.

Such a pipeline does not fix a level; the item chooses it. The `review`
knob of an enqueue sets how many independent reviewers the stage owes:

| Level | Reviewers (`archon_pipeline::spec::reviewers`) |
| --- | --- |
| `none` | 0 |
| `standard` | 1 persistent reviewer (may escalate to 1 additional reviewer; max 2) |
| `strict` | 2 (`STRICT_REVIEWERS`), second reviewer mandatory |

An enqueue that names no level gets the declared `level`, raised to the
ceiling's when the ceiling asks for more (§18.2), and one that names a level
above the ceiling is refused like any other knob. The resolved level is
stored with the item and frozen with the run. A pipeline with gated review
stages keeps the level those stages run: `knobs::review_of` refuses another
and names the pipelines that take one.

The level binds the named stage. Its agent's contract gains a
`## Review on record` section (§8.6), it may delegate whenever the level
asks for a reviewer, and its `complete_task` must carry in `structured`

```json
{"review": {"verdict": "pass", "reviewers": ["<agent id>", "…"]}}
```

naming the agent of each reviewer the pass rests on, a failed one whose
findings were fixed included. Each reviewer's own `complete_task` carries
its verdict on the commits it read:

```json
{"verdict": "pass", "head": "<commit>", "base": "<commit>", "findings": []}
```

Where Aether auto-completes a Codex reviewer from its final text, the verdict
object arrives as the whole `summary` with no `structured`, alone or as the
`structured` of a written-out `complete_task` call (`{summary, structured}`),
or, with no fenced block, opening the summary on lines of its own with text
after it that holds no `{` (`run::leading_json`). Text after such an object
that states a verdict takes a reviewer's pass back as text after a `VERDICT:`
line does (`Verdict::json_taken_back`; a stage verdict is never read from that
JSON, so it is not checked there). A `head` or `base` the JSON leaves out or
null comes from a `structured` without a verdict, else from the summary's
`head:`/`base:` lines (`review::Verdict::read_json`), so a delta read stays one.
Archon reads it only then, and a `structured` that states a verdict always
wins, though a structured pass whose summary's `VERDICT:` line or JSON
verdict does not pass is refused. A `VERDICT:` line beside `head:` and `base:` lines is read too, each
at the top level as the verdict line is. Any verdict, a structured one
included, whose `structured` `head`/`base`, summary JSON and top-level
`head:`/`base:` lines name different commits is refused. Summary JSON with
no `verdict` key is evidence, not a verdict. Prose is no verdict.

A completion without the record, with any other verdict, or with a pass
that names fewer reviewers than the level asks for fails the run at that
stage with what is missing: nothing loops, no later stage starts and
nothing ships. At `none` nothing is owed and the contract says to delegate
no reviewer.

A pass is checked against Aether and the run branch, not taken from the
lead (`executor/review.rs`). When the stage settles, `archond` lists the
lead's descendants once (`list_agents`, the call the owed stop of §6.3
makes) and reads the task result of each named agent (`get_task`). Each
must be a different direct child that completed with a verdict: a
cancelled, failed or running child, a grandchild, or a child that returned
no verdict (a builder) is refused. The verdicts are then placed on the
branch in the run's workspace (`executor/review/coverage.rs`): every `head`
must be a commit the branch holds; a `base` at or before the fork from the
base branch, or none, means the whole change was read. The fork is the merge
base of the head with the local base branch and `refs/remotes/origin/<base>`
together, so after a refresh (§13) merged a newer base the change is read
from that base, conflict resolutions included; a delta's `base`
must be a head another named reviewer read. If none is, the lead's other
direct children that completed a task are read and placed too, those not on
the branch left out; the ones anchored with the named reads join the check,
so their fails stand until answered, but only named passes count, and they
are stored as `review.implicit_reviewer_agents`. Archon reads them only for
a lead no other stage run of the run names (a kept agent's earlier reviews
cannot be told from this attempt's), only once none of its direct children
is still live, and a result Aether cannot show refuses the review rather
than being left out. Whatever the record names, every fail returned by a
reviewer of the stage attempt (from the review-round tally, so a resumed
lead's earlier attempts are not read) stands as a named fail would: the
review is refused, with the reason, until a counted pass reads past it. A
fail fails whatever its findings; one listing only follow-ups adds no review
round, but the tally keeps its head, so it stands after Aether forgets its
reviewer. A tally an earlier archond began kept only blocking fails' heads:
there a left-out reviewer Aether forgot refuses the review. A pass counts when it read the
branch head, or when a counted pass read every commit after its head
(`base` at or before it). A fail never counts and must be followed by such
a pass, or by a later fail that read every commit after its head and was
itself followed so (a fix of a fix, each reviewed as a delta). The level
counts whole-change reads on the branch, each a pass that holds or an
answered fail, and one named pass must have read the head: after a fix, an
anchored delta pass of the final head completes the review. The record
names the named passes and the named whole-change fails they answered, so
a strict review whose first reads failed still names three; a review whose
named reads make a shorter record is refused, as is one with fewer reads.
Fewer fail the run with the reasons. Review rounds count commits with at least
one blocking fail.

The initial review order calls for an exhaustive Round 1 against the original
request, returning all critiques at once with concrete evidence where possible
(`file:line`, command and output, screenshot for UI, or brief/doc quote) and
blocking by impact only (nits are non-blocking). The lead agentically chooses
the initial reviewer's model and effort from the allowed models sized to the
change's risk and importance, stating one line of why; if the item's model
plan pins `<stage>.review`, that pin overrides the lead's choice.

One persistent reviewer handles every round of the stage attempt (reused via
`send_message` or resume rather than spawning a fresh reviewer per round). On
later rounds the lead fixes the whole list, and the reviewer verifies those
fixes plus anything the fixes broke, raising no new unrelated findings unless
severe. Reviewer 1 may finish on its own or request ONE additional reviewer
(`escalate: {model, focus, reason}`); on `strict`, the second reviewer is
mandatory. The lead passes Reviewer 1's findings to the second reviewer, fixes
both lists, and lets each reviewer verify its own findings. Hard caps: at most
2 reviewers (`MAX_REVIEWERS_PER_ATTEMPT`) and 3 review rounds
(`REVIEW_ROUND_CAP`) per stage attempt; a third reviewer request is refused.

**Admission and delivery on incomplete review.** A reviewer blocked by
`max_parallel_agents` is paused to wait for a slot (`executor/review/admission.rs`),
never cancelled, and waiting does not consume the 2-reviewer cap; it resumes
in FIFO order as slots free. An unreadable verdict triggers at most one restate
request to the same reviewer. When the lead finishes and commits cleanly but
review does not end in a pass (3-round cap, unreadable verdict after one
restate request, or 2-reviewer cap), Archon delivers the committed work with
`REVIEW: incomplete: <reason>; open blocking findings: <count>` and the open
findings list below it in both the stage summary and PR body. The stage still
fails when the lead fails, there is no commit, or the work cannot ship.

Outside that delta path, the whole-change reads
judge the change's tests once; a later read (a re-review, a verdict that answers in
`resolved_findings` or `findings[].id` an ID Archon recorded before it (handed
on by an earlier attempt, or of a reviewer created before this one; never an
unknown ID or one of its own), or any read of a later round as below) that
finds a missing or weak test anew marks it `"category": "test-gap"`, and Archon reads it as a follow-up
whatever its `blocking` mark (`Verdict::read_result_settling`). A later fail whose
only blockers were such gaps reads as a pass with them as follow-ups, so a fix
round no longer starts another because each reviewer finds one more test to
ask for. A defect, in the change or in the fix, blocks as before, and so does
an earlier ID still open or a gap the first whole reads listed. In a later
round (a re-review; a read after findings an earlier attempt handed on; a
reviewer delegated after a fail was read, whatever head it reads; or a read
after a reviewer created before it failed another head), whether or not it
answers that fail's IDs, a fail whose
blockers are all new, none a test gap, and none states a `failure_scenario`
(the input and the wrong result or crash) is refused as no verdict and
counts for no round. A later round thus fails only on an open finding or a
concrete new failure. Under the probe rule, a new blocking finding gives `citation`
(a short verbatim quote of the request, or a spec or doc line with its path)
and `probe` (`{"command", "expected", "observed"}`, all filled). If the issued
contract permits inspection proof, a code `evidence` object with `path`, a
positive `line`, and a verbatim `quote` can replace the probe. Before any
other check, at the reviewer's `submit_verdict` and at the gate (both also reading a
later round's new test gap as a follow-up), one lacking
either is marked `"blocking": false`, a follow-up, never a refused record
(`unproven_blockers` in `review.rs`), so a reviewer's own opinion of the
expected behaviour never starts a fix. An ID recorded blocking that a
re-review lists again needs no new probe, but still `citation` or `evidence`.
Only the first finding of a list to give an ID upholds it, the one Archon records
as continuing that finding (`continued_ids`): a later finding under the same ID
is a new one and needs its own citation and proof. The upheld finding keeps the
probe recorded for it when it states none (`keep_recorded_probes`, from
`PriorRounds.probes`, which `recorded_probe` reads back from the finding as
recorded). Each later blocking listing of the ID can reword that record if
it preserves the probe or inspection proof (`record_finding`). A resumed
lead receives the same evidence a live lead receives.
Both read one classification (`Classified` in `review.rs`), so a head written in
capitals or abbreviated, or an earlier ID answered only in the summary's JSON, puts the
live check and the gate in the same round.
A lead whose contract was issued before probes (`issued_before_probes`: the review
section of its stored contract lacks the probe rule every such section now states; the
rule quoted in a later section, a lesson or a brief, is none it was issued) keeps
its rule: a blocker gives `citation` or `evidence`, and one with neither is
refused as malformed and counts for no round (`uncited_blocker`). Its reviewers
are told that rule too (`reviews_before_probes`: its review section holds it to a
review): the order beneath the request is the earlier one
(`REVIEWER_ORDER_BEFORE_PROBES`), and so is the shape an unreadable reviewer's
replacement is given (`restate.rs`). A finding's
recorded description carries the citation and the probe or inspection proof
as JSON. Every list of open findings Archon hands a lead carries that text.
Each report keeps `seen`, how many children the lead
had when its task settled by Aether's event order (`created_before_settled`),
however late Archon reads it, so a reviewer created at or past it was delegated
after that fail. Only the lead's own children count: Aether lists every
grandchild after them, so a worker's child never shifts a reviewer's place; parallel reads, delegated before it settled, are one round
(`PriorRounds`). A backend whose events cannot say counts the children at the
read. A fail an older archond kept without `seen` falls back to the head. One blocker that stands keeps the whole fail, vague
blockers with it, so no stated defect is lost. Nothing passes by that
refusal: the lead must replace the reviewer, and the gate reads the
replacement as before. A delta re-review must confirm each blocking ID before
the change ships. An explicit still-open disposition after a resolution
requires another confirmation. At `REVIEW_ROUND_CAP` (three), the lead stays
live while it commits fixes for all open blockers. The live-stage sweep checks for a descendant
commit on the run branch and a `Review-Fix: <id>` trailer for every blocker.
Once those commits exist, the lead delegates one final review of that exact
delta. Archon can adopt one already-started confirmation and checks its base,
head, and explicit dispositions against the authorized scope. The cap never
leaves the lead waiting on a message that does not come.
Events start the count, but a reviewer's `task.completed` arrives while Aether
still lists it live and the event after it can be lost, so the sweep counts
too: each pass for a stage waiting on its lead, and once a minute for every
other running stage. So a capping fail no event counted still starts the cap,
and a stop saved but never issued is issued, whether or not the count
succeeds. A child whose result cannot be read keeps every later child unread,
so no verdict is read without the finding IDs before it; what was read up to
it is saved. One that cites a finding ID of an earlier reviewer not read yet,
still listed live or with its event still to come, waits for it the same way.
While trailers are missing,
archond tells the lead which capped IDs have none after which head, and tells
it again each time that changes, back to an earlier list included. A stage
whose count or handoff fails (git, Aether) for `REVIEW_CAP_WAIT_MINUTES`
without one success, while its review is capped or its unread children could
cap it, is ended too, the error in its reason. A reviewer still listed live
that one of them waits on counts as unread here. If the children cannot even
be listed, a review one round short of the cap is bounded the same way.
After `REVIEW_CAP_WAIT_MINUTES` (30) with no
child of the lead running, counted for the trailers from the cap or the
lead's last commit, and for the confirmation reviewer from its instructions,
archond ends the stage itself with the `ESCALATE:` error below, naming what
it waited for. A tally saved before the bound existed, with its confirmation
instructions delivered, is swept too until its confirmation passes, and its
bound starts at that sweep. The reviewer must explicitly resolve every capped ID and pass the
delta. A new or unresolved blocker ends the stage. The normal branch and
coverage checks still apply. When a finding list is too large for an inbox
message or a resumed objective, it is written in full to an ignored file
under `.archon/reports/` in the shared worktree.
When the cap stops the stage, it fails with an
`ESCALATE:` error, marked first like a stall (§16) so its cancel does not
settle it as cancelled, and retried by the next sweep when the cancel goes
unanswered. The error names the last failed head and the orchestrator's three
choices, ahead of the findings so a clipped summary keeps them: continue with
a non-fresh `retry_item`; accept the head with a `retry_item` whose
`brief_append` moves the open findings to follow-ups, and whose new lead has
the head read whole again by as many reviewers as the level needs; or stop by
leaving the item failed. The cap is per stage attempt, so the retry's run gets
three rounds of its own.

Reviews carry across runs on one branch. When it checks a stage, archond also
reads the completed `reviewer` children of the same stage's leads in the item's
earlier runs with the same branch and worktree (`carried_reads`), and places
their verdicts like the lead's own. Once a carried read's head is one the
branch no longer holds, after an amend or rebase, the history is rewritten and
nothing is carried, so the run owes the whole review again; a fresh retry is on a new
branch and carries nothing; a `review` item's frozen head carries nothing
(a pass kept for its owed comment is credited apart, below). A
carried read anchors the lead's deltas, and every carried whole-change read
counts toward the level, so a lead whose carried whole reads make the level
owes one named reviewer, a delta of its own commits from the last reviewed
head, and one whose carried reads fall short owes the whole reads they lack
as well; the contract says so. A carried
fail stands as one of the run's own would, until a pass reads past it. A run
whose own named reads make the level by themselves is judged without the
carried ones, as on a fresh branch: that is how an accepted head ships. The
record lists the carried reviewers after the named ones. A lead that delegated
no reviewer ships on the carried reads alone (`carried_only`): every carried
read is judged first, so a fail the record leaves out still stands, and then
the reviewers the record names, at most 12, must make the pass themselves
beside the carried reads it leaves out, so one of them passed the final head.
The full-history check pins the commit and checks its tree against the ship
record. Both a named selection and a correction use that commit, including
the diff Archon asks a new reviewer to read.

If all carried readers fit in the record, a refusal offers their IDs.
Otherwise `carried_cut` places the reads at the pinned commit. A read from
the merge base counts as a whole-change read. The first candidate gives
priority to a passing reader of the final head, its anchors, and whole-change
readers. A reviewer can be omitted while the remaining names still pass
coverage. Omitting a reader of a rewritten commit discards the unnamed
evidence. Naming every such reader keeps the other carried evidence
available. If removing readers in priority order cannot fit the record,
Archon checks other combinations of reviewers for sufficient coverage.
It verifies the resulting offer using the same named-review check as a
submission. If no set fits, Archon checks whether one new whole-change
pass would suffice. The refusal requests that review or the number of
whole-change reviews the level requires. An earlier review
Aether cannot return is logged and carries nothing; when it is a fail an
earlier attempt's round tally recorded, nothing at all is carried, so that
fail cannot go unanswered. Aether 1.4.1 and 1.4.2
cannot wake a lead whose run ended (`wake` and `restart` need a live parent,
and the run node is retired with the run), so a retry never resumes the
escalated lead. Archon does not edit the brief for it: the orchestrator's
`brief_append` on the non-fresh `retry_item` gives the new lead the head, the
open findings and the delta review. When a review leaves a blocking finding
open, archond sends the lead the open blocking findings and their IDs for the
next review. The note lists only blocking findings, never follow-ups, and
none is sent when no blocking finding is open, from this review or an earlier
one: a pass that leaves an earlier blocker open is told again. The open set
is the gate's own: the attempt's verdicts and the reads carried from earlier
runs are placed on the branch and judged by the functions the gate judges
with (`coverage::note_blockers`, `open_blockers`), for the record that names
every reviewer of the attempt. As the gate's `in_play` keeps reads, a delta
read nothing anchors counts for no record, so its pass resolves nothing and
its fail stands beside the reads in play. So a carried blocker keeps
its one ID across a retry, only a pass that holds for the current head
resolves one, and ancestry, never reviewer order, decides IDs and resolutions,
on divergent heads too. Only the
settle of a reviewer whose verdict was read sends one; another child
settling, a helper or an unreadable reviewer, does not. A verdict is read
only once Aether lists its reviewer completed, which it does seconds after
the task's `task.completed`, so a child's `agent.completed` counts the
review again and sends the note then, with that verdict in it. The note is keyed by the stage run, that reviewer and the list, so a
later review leaving the same blockers open is told again. The note each
settle owes, or none, is saved in the review tally (`findings_notes`) before
it is sent, so a replay resends exactly that note under its key and Aether
drops it, even when verdicts read since changed the list. Every review note goes as Archon's
trigger, never `send_message`: Aether labels a message from Archon's socket
an authenticated operator instruction, and the fleet pump would record it
as the operator's words in that inbox. In each re-review the lead includes the
open findings and their IDs. A reviewer returns the IDs of confirmed fixes in
`resolved_findings` and lists a finding still open again in `findings` under
its `id`. Each `resolved_findings` entry is the ID string, or an object with
that `id` and an optional `status`: absent or `"resolved"` confirms the
finding, `"withdrawn"` settles one the lead disputed (it quoted the request
or spec text that refutes the finding, in a commit with the finding's
`Review-Fix` trailer, and changed no code for it) and the reviewer does not
uphold, `"open"` does neither, and a reviewer's `submit_verdict` refuses any
other value, or an entry naming no finding ID, so none is dropped unseen.
Other fields beside the `id` (`summary`, `resolution`, ...) are notes the
gate never reads. An ID the same review also lists in `findings`, or gives
`"open"` or an unknown status in any entry, stays open
(`review/resolved.rs`). A confirmation counts only when its review read
every commit since the finding was last listed open: the whole change, or a
delta from the failing head or from a later read listing the ID. While the
gate holds a blocker open, its refusal says for each ID why: which passes
read past the fail without confirming it, or why a confirmation does not
count (the branch no longer holds its head, its pass does not hold for the
branch head, it read the failing head or a commit not after it, a later read
lists the ID open again, or its delta starts after the failing head).

In a fix review under the new orders, each new would-be blocker states a
`failure_scenario` and its own `classification`. A `regression` cites changed
lines in `delta_lines`. A `serious-security-or-data-loss` finding blocks even
if it predates the fix. A `pre-existing` finding becomes a follow-up only
when `paired_heads` shows the same failure at the same location. It gives a
shared path and a full commit, positive line number and matching code quote
for the first failed head (first reviewed if none failed) and delivered head.
When the latest reviewed base differs from the first head, the comparison
also needs the matching line at that base. A mandated blocker or one with
missing or inconclusive evidence stays blocking. The gate counts the
classified findings individually, so follow-ups in a mixed list add no
blockers. The delta gate checks prose on both sides of the verdict and
outside its JSON record. A positive blocker count, an explicit remaining
blocker, or ambiguous prose disputes a pass even when every open ID is
confirmed. Only the structured record can establish settlement.
Archon assigns each new finding an ID from its reviewer agent and ordinal.
An anchored pass may settle an omitted disposition when the reviewed delta
includes a retained, non-merge commit with that ID's `Review-Fix` trailer
that changes the recorded finding path. The fix must stay untouched through
the delivered head, including when a later edit restores the fix's contents.
An explicit `"status": "open"` vetoes inference, even on a covering pass with
empty `findings`. The gate keeps explicit open IDs from omitted children
without counting their passes, including results without a reviewer report.
That includes saved open IDs when a retry carries the rest of the earlier
review. A carried-only submission also answers the current attempt's
persisted objections.
Pathless findings and edits after a fix need
explicit confirmation within review scope. Standard review's watchdog allows one
active reviewer and refuses another on a head whose review already holds.
The stage's `structured.review_rounds` records each review's verdict, model
and finding count by round, and when each finding was discovered and resolved.
The persisted delivery decision takes precedence over a reviewer's claim of
resolution. A same-branch continuation gets every ID the gate held open.
A refused precheck preserves those IDs if the lead subsequently fails.
A resolution credited to a reviewer from an earlier attempt retains that
reviewer's ID in the finding history.
The review tally versions the interpreted verdict, its base and explicit open
IDs. A saved fail stands across upgrades whether Aether still lists the child.
An earlier blocker needs explicit confirmation if a later legacy fail could
have held it open and its saved verdict has no open disposition data.
The tally distinguishes unreadable results from readable results with no
verdict. Pruning a child leaves any unreadable result owed. An older tally
with unknown scope supplies no confirmation or whole-change coverage.
If the gate inferred any blocker resolution, the stored approval binds
delivery to the exact reviewed commit. A tree match alone cannot account for
edits and restores after settlement. Legacy approvals without a record of
whether inference was used also require the reviewed commit.

A `review` item's required pull request comment is kept apart from its
review (`executor/review_post.rs`). Only the stage that holds the item's
review reports the post, in `structured.publication` (`state` `prepared`,
`posted` or `refused`, with the `body` verbatim and the approval's
`reason` as text); a verdict stage that holds none, or a reviewer the
lead delegated, is refused when it reports one. The field is a review post
only in a pipeline that declares `[pipeline.review]` and delivers nothing:
an item that reviews no pull request, and a pipeline that declares no
review, keep any `publication` of their own unread. A malformed report, or a body that is
empty, longer than GitHub's 65,536 characters or does not name the reviewed
head in full, is refused and nothing is kept, so nothing is posted that a
refusal would lose. Once `submit_verdict` has verified the review, a
`prepared` report reads the pull request's live head with `gh`: moved off
the frozen head, `submit_verdict` refuses it and tells the lead not to post,
and drops the kept post once it has confirmed, under the store lock, that
the stage still holds its run; an answer that gives no head is an error
that keeps it. Otherwise archond keeps the pass, the frozen head, the fork,
the verified reviewers, the stage and the comment under
`review_post:<item>`, which history retention prunes with the item.
Finishing the run writes what its final record leaves of the post, and the
blocker for one still owed, in the transaction that settles the run. A
succeeded run whose post is `refused`, only `prepared`, or has no final
`publication` leaves the item succeeded; that `Blocker`, naming the reason
and how to authorize the post, is the run's completion notice (no `Outcome`
follows to resolve it), and the item's own summary leads with it, so the
orchestrator's `item_finished` news and an initiative's aggregate carry it.
A final report that cannot be read raises a "post refused or unconfirmed"
blocker instead of a routine success. `get_stage` of the review stage shows
the kept comment. A `posted` report forgets the kept post at settlement,
after the gate has read it. A run that does not succeed forgets a pass its
own reviewers made, and any kept pass once its lead had reviewers of its
own, as Aether lists them or as the attempt's review tally recorded them
(or Aether cannot say); a run that only posts an earlier pass leaves it
kept, and so does a failing check of a worker Aether still lists, which
the tally holds beside no reviewer's report. A `retry_item` reads the live head with `gh` first. Moved, it refuses
the retry, which could only review the frozen head again: a new `review`
item reviews the new head. A fresh retry drops the kept post in the
transaction that queues it and reviews again, so it is refused while
another item depends on the review, settled or with its pass kept.
Otherwise the kept post stays, and stands as the review's pass for the
items stacked on it while the retry runs. Should that retry lose the pass,
by reviewing again and failing or by dropping the kept post, an item
stacked on it stays held to the review as its run history recorded it
(`onto::passed`), and its delivery is refused until the review item passes
again: a later run that succeeded with no verified review of its own does
not release it, whether or not a pass is still kept, as a succeeded review
stands only on the pass its own run verified. A pass the run went back on
is not one: a later attempt of the review stage that ended with no
verified pass, as a steer that sends the run back and then skips it
leaves, outdates the earlier attempt's (`review_post::newest_review`,
`onto::standing_fork`). Finishing such a run drops its own kept pass, and
another run's once its lead had reviewers of its own, as a failed run
does. A retry of a review that holds no pass (`onto::holds_pass`)
is not refused for its dependents. That delivery reads the pass once more
under the store lock as the last thing before `git push` starts
(`ship/deliver.rs`): the push's token and destination are read first
(`remote::prepare`), and the worker that runs the push asks only once its
command is ready, the shadow opened and the operator's URL rewrites and
hook names resolved (`stack::push_unless`, `DaemonGit::output_unless`). So
a pass lost or replaced while its checks ran, or while the push was
prepared, ships nothing. No lock is held across the push itself. The head is read with
no lock
held, so the retry confirms, under the store lock that queues it, that the
kept post is still the one it planned for: a finish that kept, changed or
dropped a pass meanwhile refuses the retry as unavailable, and nothing is
queued. A fresh retry confirms it first before it marks the item or tears
down its Compose resources. The store refuses a requeue that names an approved-intent key
among the keys it drops.

One predicate, `review_post::deliverable`, decides both what a lead is told
and what it is credited: another run's kept pass for this stage, whose
source stage's verified record in the store still names the same
reviewers, while no attempt of this run's stage tallied a reviewer of its
own. Such a lead only delivers. Its objective is the delivery in place of
the stage's prompt, its contract loses the review and Delegation sections,
and its pull request section states what was reviewed instead of briefing
a review. A lead replaced within the run that kept the pass is told to
review again, as that pass is never credited to its own run. At
`submit_verdict` the delivering lead is credited from that record, never
from Aether, unless it or a lead it replaced in this run delegated a
reviewer, as Aether lists them or a tally recorded them; a worker is no
reviewer. It names the kept pass's reviewers, in any order. Its branch must
still be at the kept head, and the pull request must still start, on its
base branch as GitHub shows it, at the fork the reviewers read from: a
base branch that moved is refused, the lead is told to post nothing, and
a `--fresh` retry reviews again. A pull request retargeted since is refused
the same way, but a retry keeps the frozen base branch, so the lead is told
that only a new `review` item reviews it. One GitHub shows no base commit
for, or whose head shares no history with its base, has no start for any
item to review from: the lead is told that nothing reviews it until GitHub
shows a base its head shares history with, and to retry the item then. A
lead with reviewers of its own, or whose
run's replaced lead had them, is judged by them alone. Archon never posts
the comment itself.

A child of a live, owing lead delegated with role `reviewer` that
completes with no verdict the gate reads (`executor/review/restate.rs`) is
told to the lead at once: archond records the reviewer under
`review_restate:<stage run>` and sends one note keyed
`archon:restate:<stage run>:<reviewer>` with the reason and the result shape
for a replacement reviewer. The note reaches a running turn at its next model
call. It does not interrupt the turn: on codex an interrupted turn could end
with the note read and the lead parked for mail that never came, until the
item's deadline. A lead that completes first meets the record precheck, which
refuses the same reviewer. A replayed event resends only the keyed note; a
stage attempt gets at most `MAX_NOTES` (two) and a resumed one (§6.7) none.
The note reads nothing as a verdict: the gate judges the record unchanged.

A reviewer whose tools could not run (a sandbox or mount failure) completes
with `"verdict": "unable"` and a `reason`, never a fail: it read nothing, so
`Verdict::read_result` refuses it as no verdict and it counts for no round.
A reviewer whose task failed (not Aether's cost-budget stop) gave no verdict
either and is read the same way. Its lead gets a distinct note, recorded
under `review_unable:<stage run>`: replace that reviewer on one of the other
reviewer models its contract names (the issuing spawn's `exempt_models`), or
on the same one when it names no other. Aether does not say which reviewer
replaces which, so a reviewer delegated after a failure settled (each record
keeps how many children the lead had then, as reports do) stands for its
replacement: if it cannot run either, the note asks the lead to `fail_task`
with `REVIEWER INFRASTRUCTURE:`, and later ones are left to the gate; a
readable one closes that failure alone, and after a stop closes nothing. A
parallel reviewer delegated before gets its own replacement. The record holds
eight failures; each one past it gets the stop note too. An earlier archond's
record (agents alone) reads as failures any later one replaces. That prefix
ends the run at once, like `BLOCKED:` and `ESCALATE:`, as no fix loop can mend a
sandbox. The run is classed `infrastructure`, never `review`. When
the same result is the ship record (§8.7), the branch head must hold the
record's `tree`, the tree delivery later checks: what ships is what was read.

The counted agents and the models Aether ran them on are stored as
`review.reviewer_agents` and `review.reviewer_models` (with
`review.implicit_reviewer_agents` when earlier reviewers anchored them); otherwise `archond`
stores `review.unverified` with the reason, and the engine fails the run
at that stage with it; learning counts such a stage as no pass. These keys, and the `reviewer_model(s)` and
`reviewer_agent` a 1.0 record held, are Archon's: whatever an agent wrote
under them is removed before the result is stored, so a lead cannot supply
its own finding. Records stored by 1.0 still read as they were. While
Aether cannot be asked the stage stays live and the pump's reconciliation
settles it later. What a reviewer concluded is its own report; Archon binds
that report to the commits it names.

Archon then appends `REVIEW: pass, by <model> (agent <id>), …`,
`REVIEW: incomplete: <reason>; open blocking findings: <count>` (with the open
list below it when committed work ships past a review cap or unreadable
verdict after restate), or at `none` `REVIEW: none, as this item's review
level asks`, as the last line of the stage's summary, from the structured
data, so a later stage and the pull request body carry the record rather than
the lead's prose.

A pipeline that still ends in a `ship` stage of its own may also record
`{"review": {"verdict": "skipped", "reason": "…"}}` at `standard`, for that
agent to judge (`REVIEW: skipped: <reason>`). Where archond ships, nothing
judges a skip, so only a verified pass counts.

### 8.3 Stage prompt files

A stage prompt is Markdown with `{{placeholders}}`. It becomes the stage
agent's task `objective`. The stage contract (§8.6) is added separately as
`config.instructions`, so pipeline authors cannot omit it.

### 8.4 Template variables

| Variable | Value |
| --- | --- |
| `{{task.title}}`, `{{task.brief}}` | From the queue item. |
| `{{repo.name}}`, `{{repo.path}}` | Registry entry (empty when no repo). |
| `{{workspace}}` | Absolute path the agent works in. |
| `{{branch}}`, `{{base_branch}}` | Run branch and its base. |
| `{{base_commit}}` | Where the run branch forked from its base: the merge base with the local base and `origin/<base>`, the newer one; the base's name when none is known. Prompts diff against it, never the local base. |
| `{{ship.mode}}` | `pr` or `local`. |
| `{{ship.auto_merge}}` | `true` when the item's `merge` knob is `auto` (§18), else `false`. |
| `{{stage.id}}`, `{{attempt}}`, `{{fan.index}}`, `{{fan.count}}` | Position. |
| `{{run.id}}`, `{{item.id}}` | Archon ids. |
| `{{feedback}}` | Failing verdict summaries and findings from the gate that looped back here, or the operator's feedback on a revision. Empty on the first attempt. Appended to the prompt when the template does not use it. |
| `{{team.role}}`, `{{team.roles}}`, `{{team.branches}}` | Team stages only: this slot's role, every role, and every role's branch for this attempt (comma-separated). `{{workspace}}` is then the role's worktree. |
| `{{previous.<stage-id>.summary}}` | Latest completed summary of an earlier stage, with fan-out summaries joined (a team's labelled by role). |

Substitution is literal. There is no logic and no escaping. `{{{{` produces a
literal `{{`.

### 8.5 Built-in pipelines (v1)

| Name | Stages | Nudges |
| --- | --- | --- |
| `direct` | implement (work, holds the review) | tier = balanced. The pipeline an item that names none runs. One agent implements a change one author can make and check, whatever its size, runs the affected checks, commits and returns the ship record; the cheapest path to a shipped change. Review level `none` unless the item asks (§8.2); the agent escalates what turns out risky. |
| `adaptive` | build (work, `allow_delegation`, holds the review) | tier = balanced, independent_reviewers, `[pipeline.workers]` balanced/medium/at most 4. One lead builds or delegates independent work with clear ownership and interfaces, verifies the integrated result, and has it read by as many reviewers as the item's review level asks. Review level `standard` unless the item asks (§8.2). |
| `refactor` | baseline/characterize → refactor → verify (test, all_pass, goto refactor ×3) → review (1, all_pass, goto refactor ×2) | tier = balanced, independent_reviewers. Structure-only changes; use `direct` for behaviour changes. |
| `performance` | measure → optimize → verify (test, all_pass, goto optimize ×3) → review (1, all_pass, goto optimize ×2) | tier = strong, independent_reviewers. For a specific slow path with a measurable goal; use `direct` for ordinary changes. |
| `agent-testing` | plan → exercise (fan_out 2, report) → report | Agents drive the product as a user would and report defects. workspace = worktree |
| `code-audit` | scope (work) → audit (fan_out 3, report) → report | Security, reliability and maintainability lenses produce HTML with high/critical issue drafts. No code changes or ship. workspace = worktree, tier = strong, independent_reviewers. Use `ask` for one question. |
| `e2e-testing` | setup → e2e (test gate, goto setup ×1 for an environment finding) → report | The report stage produces HTML and screenshots under `.archon/reports/` for Lavish. |
| `e2e-strict` | setup → e2e (test gate, `scenarios = "strict"`, goto setup ×1 for an environment finding) → report | As `e2e-testing`, but archond fails the run on any failed, skipped or missing scenario of the manifest setup writes, with no loop back. |
| `release-journey` | setup → journeys (test gate, `scenarios = "strict"`, goto setup ×1 for an environment finding) → report | Runs the repository's `.archon/journeys.toml` journeys in the shipped artifact, with real engines, in a private stack; archond fails the run on any journey run that does not pass ([journeys.md](journeys.md)). |
| `review` | review (work, `allow_delegation`, holds the review) | tier = balanced, independent_reviewers. Queued `onto` someone else's pull request, a fork's included; no `[pipeline.ship]`, so it commits and pushes nothing. Its lead has the frozen head reviewed at the item's review level, `standard` unless the item asks (§8.2); a pass lets the operator merge that pull request at that head (§18.6). |
| `ask` | answer | workspace = repo-readonly (a disposable snapshot of the repository's `HEAD` commit, §13), requires_repo = false, tier = balanced |
| `errand` | errand (report) | workspace = scratch, requires_repo = false, tier = balanced. A small job answered in its summary and optionally as one self-contained Lavish page. No repository changes or outward side effects; read an attached checkout only, and run code on a throwaway copy in scratch. Other files are temporary and collected after `worktrees.gc_after` (default 7d; §13.2). |
| `design-doc` | research → critique (1, all_pass, goto research ×2) → report (HTML design/RFC) | workspace = worktree, requires_repo = true, tier = strong, independent_reviewers. Before a large or ambiguous change; no product-code changes or shipping. Use `proposal: lavish` for design and implementation in one item. |

The first four change a repository. Each declares `[pipeline.ship]`, so
archond delivers its change once the last stage passed (§8.7) and none has
a ship agent: each takes the ship record from its last committing stage.
The `propose` and change-report stages the autonomy knobs insert (§18.1)
use the shared prompts in `pipelines/_shared/`.

1.1.0 removed the built-ins `quick-pr`, `default-pr-review`,
`strict-pr-review`, `team-pr`, `bugfix`, `docs`, `dependency-upgrade` and
`test-coverage`: `direct` and `adaptive` at a review level cover them.
Naming one fails with its replacement unless a user or repository pipeline
of that name exists, and a run already going keeps its frozen pipeline
(§6.6). `team-pr` lives on as `docs/examples/pipelines/team-pr/`.

`swarm` was removed after that: enqueueing it with no user or repository
pipeline of that name is refused with the message "swarm" was a built-in that
Archon removed; use adaptive, whose lead can delegate independent parts,
or docs/examples/pipelines/swarm as a user pipeline. An item queued on it
before the upgrade fails at start with that reason and blocks nothing else.
Its files are the example user pipeline `docs/examples/pipelines/swarm/`, which
keeps the team-stage machinery (`kind = "team"`, `roles_from`,
`.archon/swarm-plan.json`, roster messages) available to user pipelines.

`direct` and `adaptive` have no review stage: the stage agent delegates the
review, and the item's review level decides how many reviewers that is
(§8.2). An item that names no pipeline runs `direct` if it asks a review
level, else its repository's `default_pipeline`, else the configured one,
else `direct`; `adaptive` runs only by name or as a default. Either takes
any level the ceiling allows (§18.2). At `none`
under `tools = guarded`, `direct`'s agent is a leaf: it cannot delegate, and
its contract carries no delegation section.

### 8.6 Stage contract (appended as instructions)

> You are one stage of an Archon pipeline. Work only in `{{workspace}}`. Do
> not ask the operator questions. If you cannot proceed, call `fail_task` with
> an error starting `BLOCKED:`; if the task does not fit this pipeline, with
> one starting `ESCALATE:`. When done, call `complete_task` with a concise
> `summary`. Review and test stages must include structured
> `{"verdict":"pass"|"fail","findings":[{"severity":"…","blocking":true|false,"title":"…","detail":"…","path":"…"}]}`
> and must end the summary with `VERDICT: PASS` or `VERDICT: FAIL`. Ship
> stages include `{"pr_url":"…"}` or `{"commit":"…"}` in structured data, and
> never amend, rebase, squash or reset the commits they are given: only a
> message that breaks a repository rule may be reworded, with
> `git rev-parse HEAD^{tree}` unchanged and named in the summary.
> Propose stages change nothing, write only
> `.archon/reports/proposal/index.html`, and list it in `structured.reports`.

Every contract also tells the agent to stop only processes it started, by
the PID it recorded, its process group or its Compose project, and never
by name or pattern (`pkill`, `killall`, `pgrep -f … | xargs kill`): stage
agents run as the operator's user, so a pattern kill reaches the
operator's archond and aetherd and every stage they run.
A stage in a worktree is also told how to keep a server up for a later
stage: it starts it under `setsid` and writes the PID to
`.archon/services/<name>.pid` in its worktree, a team role in its own. On
Linux the stage-end reap spares that process, the process group it leads
and its descendants while the run goes on, but not a group it only joined:
`cmd &` leaves a server in its shell's group, often the engine's, with every
stray of the stage. The run's end reaps them with the rest of what runs
from the worktree; a service whose working directory and executable both
lie outside it is not found, like any other process. A team role's PID
files are left out of the commit of its uncommitted work.

A team stage's contract names the agent's role and the other roles, keeps
it to its own worktree and role, and asks it to commit on its branch
without pushing: only commits are merged.

Every stage agent's contract also gets a `## Hang guard` section, written
when the daemon builds the spawn request: Archon sets the stage no time
limit and stops it, and everything it delegated, only when none of them
shows progress for `[limits] hang_minutes`, and, if its task has it commit,
it commits each working step, so a retry builds on it. An item with a
`deadline` adds a `## Deadline` section naming that time, which Archon
never extends. A kept agent resumed for a fix (§6.7) is told that deadline,
when its item has one, after the findings.

A stage agent that can delegate also gets a `## Delegation` section. The
daemon writes it when it builds the spawn request, from what the agent can
actually do (`allow_delegation` on its stage, or the item's `tools = yolo`),
so both routes carry the same rules, and appends it after the contract. It
states:

- a child may delegate once more, passing `leaf: true` for its own
  children: two levels below the stage agent is the limit, and the watchdog
  cancels an agent a third level down (§7.4). That is the default
  `[limits] max_delegation_depth`; at 1 every child is a leaf, and deeper
  limits tell each child its level;
- how the workspace is shared: in a writable workspace a child that edits
  gets `workspace_mode: "isolated"` and the lead brings accepted changes in
  with `integrate_workspace`, while a child that only reads shares the
  lead's workspace; in a `repo-readonly` workspace every child is read-only
  and isolation and integration are not offered;
- the item's effective model policy, in words: the allowed models (or "any
  model Aether lists"), the denied ones and the effort cap. Aether's
  `list_models` shows what is connected, not what is allowed, and the
  watchdog cancels a child outside the policy (§7.4);
- that every child is waited for or cancelled before the stage finishes,
  because Archon cancels whatever still runs when the stage ends (§6.3),
  and that a child that finished cannot be asked again, so a second look
  after a change takes a new child;
- what a child is handed: what the delegating agent already holds, in a
  few lines, and never its conversation, because a child starts cold and
  pays to read whatever it is not told; and for a reviewer the exact base
  and head commits, the changed paths, the checks run with their results
  and the commit they ran on, the known risks and the repository guidance;
- for a lead that may start workers, its own model and tier beside the worker
  models allowed, and an offer, the lead's choice and never required, to let
  its builders talk: it puts the Team coordination rules a team role gets into
  each builder's instructions and sends each a roster message (role, agent id,
  worktree and branch, owned paths) with Aether's `send_message`, which lets a
  delegated agent message its parent's subtree; builders can also use
  `list_peers`. The lead's `complete_task` structured data carries
  `builders: {started, roster, peer_messages}` (`peer_messages` null when
  unknown) and its summary says the same in one line. `[limits]
  peer_messaging = false` omits the offer and the roster guidance;
- the rules each child's `instructions` must carry. Aether copies nothing of
  a parent's instructions to a delegated child (§17), so the contract does
  not reach one: work only in the workspace it is given and never touch
  other worktrees, other branches or the operator's checkout; do not push;
  never override the git identity; ask the operator nothing; stop only
  processes it started, never by name or pattern; and read only, for a
  reviewer always and for every child of a read-only stage.

The stage a pipeline's declared review names (§8.2) gets a
`## Review on record` section in its contract: how many reviewers the
item's level asks for, the `structured.review` form that names them, that
Archon fails the run without it, and that Archon writes the `REVIEW:` line
itself. The stage `[pipeline.ship]` names gets `## Ship record` (§8.7).
Like the contract, all of this binds by instruction only; what Archon
enforces is named where it is enforced.

`Verdict::extract` reads a structured `verdict` key first (a blank, null or
unreadable one is `Unknown`), then a structured `result` or `status` that
opens with a verdict word or a `VERDICT:` label (`Unknown` when its value is
unreadable), then the summary's last
`VERDICT:` line that starts at column 0 outside block quotes (a line lazily
continuing one included) and fences, in any letter case and through
markdown emphasis. A verdict word followed by any word, in parentheses
too, before the first `—`, `:`, `;`, `.`, `!`, ` - ` or line break is a
choice or a condition and reads as `Unknown`, as does a pass that its
explanation, or a summary line after it but `head:` and `base:`, takes back
with a fail word, a second `verdict`, a negation or condition word, an
undenied blocker or regression, or a `no` before anything but a finding
(`holds_back`). A structured pass beside a summary
`VERDICT:` line or JSON `verdict`, `result` or `status` that does not pass
is `Unknown`, as is any pass beside a `blocking`, `blocker`, `critical` or
`high` finding in `structured` or the summary's JSON
(`Verdict::pass_disputed`), the inner summary of a `{summary, structured}`
wrapper included. Reviewers' verdicts (§8.2) go through the same parser.
A field that is exactly `approve_with_nonblocking_finding(s)` or
`pass_with_nonblocking_finding(s)`, in any case, reads as `Pass`, so
`pass_disputed` and the head checks still hold it; a `VERDICT:` line or
prose with those words is not read as one.

Outside the stricter fix-review order in §8.2, a reviewer's prose words `blocker`,
`blockers` and `blocking` take nothing back when its `structured` result has
`verdict` `"pass"`, lists no finding but `"blocking": false` ones, and names in
`resolved_findings` every blocking finding ID open before that reviewer. Every
other check of the prose holds. A stage's own verdict follows the rules above.

The open IDs are one set (`executor/review.rs`, `open_ids`): the gate's own
open list (`coverage::note_blockers`, which defines what is open) over the
reports of reviewers created before this one and the reads carried from
earlier runs, plus the blockers the attempt was handed by earlier attempts of
its own run that are still open in their `review_rounds`. A reviewer whose
place in Aether's listing is unknown counts every other report as earlier.

A result carried from an earlier run is read again the same way: the walk
goes lead by lead, oldest first, and judges each result against the set
built from the reads carried before it, as of the attempt that tallied it.
Reading a reviewer result never asks for the list that includes it.

With no open ID, the result is read as above. The same holds when the set
cannot be told: a record, report or branch archond cannot read, a fail
naming a commit the workspace does not hold, a lost earlier fail, and, for a
carried result, one no attempt tallied or leads whose attempts interleave.

**Restatement before completion.** Aether cannot ask a finished agent
again, and archond reads the verdict when the task settles
(`executor/settle.rs`), so the one question comes before that. A contract
with a Verdict section (`contract::holds_verdict`: a verdict stage, or the
lead of a review-only run) tells its agent to call `submit_verdict` with the
`summary` and `structured` it will finish with. `executor/restatement.rs`
answers only the agent of a live stage run whose contract holds a verdict
or requires a review or ship record. It requires an object when the caller
supplies `structured`, reads any verdict as settlement will (`Verdict::read`
or `read_review_lead`), and applies `Restatement::submit`
(`archon_core::run::restatement`). The stage run must be its attempt's
current one, the newest of its slot as the engine picks it (§6.4): after a
crash mid-replacement the superseded stage run is still live, and its agent
is refused rather than restating for the replacement. An agent can call
before Archon recorded that it is its stage's (a spawn whose reply is on
its way, a wake not yet bound to the replacement stage run). When a
`spawning` stage resumes the caller, or no stage run holds the caller and
a create was sent, the call waits up to 5 s for the record
(`spawn_recorded`, no lock held) and is then read again; any other caller
is refused at once.

A stage that owes a review or ship record submits the same result, even
when it has no verdict to restate. Archon checks the proposed records for
a result that can pass, using settlement's checks. The call returns the
refusal while the stage agent can still correct the record and submit
again. Settlement checks the result afresh against the branch and Aether.

- With nothing asked, a pass or a fail is `accepted` and keeps no state. An
  `Unknown` is `restate`: its `VerdictNote` is stored and the answer says
  what to change and to send it with `"restating": true`.
- With an ask owed, an `Unknown` sent without `restating` restates nothing:
  it gets the same ask again and changes no state, so an answer lost
  between the kv write and the agent (an archond crash, a dropped reply)
  spends nothing. A submission marked `restating`, or one that reads as a
  pass or a fail, is the restatement: `final`, stored with its reading,
  with whether its findings name the environment (`environment`) and, when
  it is no pass, with its summary and findings as a report shows them,
  clipped to 8,000 characters (`said`).
- After that every submission answers the stored final reading unread.

The record is keyed by stage attempt, `kv.verdict_restatement:<run>:
<attempt>:<fan index>:<stage id>`, not by stage run: a replacement of the
attempt's stage run (its agent woken at a deadline or after a restart, a
fresh agent after an infrastructure failure) reads the same record, so the
attempt is asked for one restatement across archond restarts, repeated
calls and replacements, and a later attempt has its own. Every terminal
path copies the record onto the stage run that ends (`restatement::bound`,
`StageRun.restatement`): settlement, a replacement, a steer's abort, a
cancelled sibling, a failed spawn. For a completed stage `bound` records
the weaker of the final restatement and the result's own reading (fail
before unknown before pass). A restated fail therefore fails whatever the
agent finished with, a restatement that still reads `Unknown` counts
exactly as an unreadable result does, and a pass is only ever the finished
result's own: the tool never turns a result the gate would refuse into a
pass. When the restatement stands over the result
(`StageRun::restated_over`), the loop of §6.4 reads the restatement's
`environment`, never the result's findings, and the failure report, which
is the `{{feedback}}` a loop passes on, shows what the restatement said
(`StageRun::restated_said`) ahead of the result the agent finished with.
The verdict, the evidence that routes it and the reason the next agent
reads come from one submission. An ask never answered,
and a stage that never calls the tool, leave the result's reading as it
is. The record is deleted when a stage run of the attempt ends and no other
one is live (`restatement::forget`): a stage run a replacement follows keeps
it, and so does a superseded one that settles late after a crash between
reserving its replacement and recording its own end (§6.4). The stall sweep
deletes any whose attempt has no live stage run, or whose run is gone
(`forget_ended`), and history pruning takes a run's leftover records with
the run (§16). The tool is one of
`STAGE_TOOLS`, so stage agents keep it in every `tools` mode; an Aether
whose `archon` server entry has no class for it treats it as `external`,
which a headless stage agent's approval policy does not gate, so no Aether
change or version is needed. Its answers never name `complete_task`: a
woken agent's task has ended, and it finishes as its instructions say.

Two error prefixes end a run at once, with no loop, no infra retry and the
stage's live siblings cancelled (`StageOutcome::ends_run`):

- `BLOCKED:` means a person must act. It becomes an item-level `Blocker`
  feed entry.
- `ESCALATE:` means the task does not fit the pipeline: larger or riskier
  than the stage allows for, or better split. The item fails as
  `stage <id>: ESCALATE: <why and what it recommends>` with an ordinary
  `Outcome`, and `item_finished` carries that text to the orchestrator,
  which decides what to do instead. Archon changes nothing itself: no
  other pipeline is started and nothing ships. A `switch_pipeline` or
  `insert_stage` steer queues the failed item again on its branch (§6.6).
  Learning records the run with failure class `escalated` (§19).

### 8.7 Shipping

How a change leaves a run is the repository's ship mode:

- `pr` (default): the run branch is pushed and a pull request opened
  against the base. It is merged only when `ship.auto_merge` is true (the
  item's `merge = auto`), by GitHub once its checks allow, or when the
  operator asks archond to merge it (§18.6).
- `local`: the commits stay on the run branch and nothing is pushed. The
  worktree is kept.

**archond ships.** A pipeline that declares `[pipeline.ship]` has no ship
agent. Its record stage returns, in `structured`, beside whatever else it
returns:

```json
{"commit": "<git rev-parse HEAD>", "tree": "<git rev-parse HEAD^{tree}>",
 "checks": ["…"], "pr": {"title": "…", "summary": "…", "body": "…"},
 "risk": {"level": "low|medium|high", "why": "…"},
 "evidence": [{"kind": "screenshot|table|output", "caption": "…", …}]}
```

`pr.summary` (optional, clipped to 1500 characters) and `evidence`
(optional, `archon_pipeline::evidence::Evidence::read`) are read beside the
record and carried on the plan; neither ever fails the stage.

`ShipRecord::read` requires full object ids, a one-line title of at most
256 characters and a non-empty body. An abbreviated id (7 to 63 hex digits,
as `git commit` prints one) is first resolved in the run worktree with
`git rev-parse --verify <id>^{commit}` (or `^{tree}`), and the full id is
what archond stores and delivers; one that names no single object of that
type is refused, saying so. 40 digits are resolved too, as in a SHA-256
worktree they abbreviate; elsewhere they stay the full SHA-1 id. The gate checks the record before the
review: a pass without one fails the run at that stage, so no delivery is
ever asked for without it. A result without `structured`, a pass that
names no reviewer, or a record whose refusal is a `Rewrite` (below) first
gets one repair turn: the stage is entered again with the refusal quoted. Every stage run carries a persisted
`record_repair` marker. `open` means a broken record of that attempt gets
the turn. The repair attempt and each later attempt of its stage are
`spent`: a broken record of one fails the run without a fix loop, as does
an invalid ship record in its `structured`, and its kept agent is not asked
for the record again. The marker is set when the
attempt starts, or when its outcome is recorded if an older archond
started it. An outcome recorded before the marker has none and is
evaluated in the order of that time (gate, scenarios, record, no stated
failure read), so a replay keeps the decision already taken. In a stage
that owes a record, a stated failure is judged first and on its merits: a
fail verdict in `structured` or the summary's last `VERDICT:` line, or a
summary that opens with `ESCALATE:` or `BLOCKED:`, fails the stage as its
agent sent it, with no repair turn. A broken record that states none is
judged before the gate and scenarios. archond records a stated failure
and a reply with no `structured` as sent (`settle::settle_as_sent`), after
the review-round cap and before its own checks of the result, so no check
rewrites what the gate must read; the gate passes neither. Every other
reply, the repaired one included, is verified in full first.
The `submit_verdict` precheck refuses with the gate's own words, each naming
the field and a valid value (`RecordError`). The check that refuses says what
answers it (`Remedy`); a refused reviewer list carries that in the record's
`review.unverified_rewritable`. The precheck counts only `Rewrite` refusals,
by stage attempt and branch head in the store's `record_corrections:` key, and
infers nothing from a refusal's words: past two corrections the
precheck refuses that head for good and tells the lead to complete with its
record rather than fail. Settlement then hands that completion to the gate
while the attempt's repair turn is open, so a refusal a rewrite answers gets
the turn; on a spent attempt it fails the completion with the refusal. It
always fails one whose review claims more than a refused record of that
head did, or nothing (a `no_change` record) after a refused `fail`. The key is
dropped with the attempt. Settlement offers no correction of its own: replies
settled as sent and failed ones never reach the cap, and the repair turn above
is unchanged. A resumed
agent's reply that goes on after its record block is its summary whole, so
its lines are read where they stand in its Markdown. A stage that owes no record
is judged as before. A run failed on a second broken record may still get
the item's one automatic retry (`[review] auto_repair`).
Stages after the record stage cannot commit
(§8.2), so what they verified is that tree.

When the last stage passes, the driver emits `Ship(ShipPlan)`: the record,
its stage, the run summary, and the pull request text (the record's, then
the `REVIEW:` line, the summaries of the stages that passed after the
record stage under `## Review and verification`, and the change report
under `## Change report`; each part clipped to leave room under GitHub's
limit). Delivery ends it with `Archon item: <id>` unless the repository's
`attribution` is `none` at that moment (`ship::pr_body`). `executor::ship` queues the plan in the run
table and delivers it off every lock:

1. **Wait for the worktree to be quiet.** While the run owes a descendant
   stop (§6.3), an agent a stage delegated to may still write; the delivery
   waits, and the settled stop starts it.
2. **Prove the worktree** (`ship::checks`). It is the worktree git
   registered for the run, not a symlink or a redirected `.git` (§13.1); it
   is on the run branch; no tracked file is modified or staged; `HEAD^{tree}`
   equals the record's `tree`; the branch is ahead of its base, counted
   from the recorded fork (`base_commit`) or a newer `origin/<base>` the
   branch holds, the local base only without a recorded fork, so a stale
   local base adds none (#341); and every
   commit that neither the base nor a remote holds has an author and a
   committer e-mail of the repository's recorded identity or
   `archon@localhost`, which archond's own merges use when git has none. The
   clean check reads HEAD through a shadow and runs no program named by
   repository or worktree config. A regular file whose HEAD blob is a strict
   LFS v1 pointer (less than 1024 bytes, with sorted keys) is also clean when
   its bytes equal that pointer, or its length and streamed SHA-256 match
   the pointer's size and oid. Only paths reported by `diff-files` are
   considered; mode changes and deletions remain dirty. Attributes do not
   establish this equivalence: the committed pointer does. The
   identity is what `git var` yields in the repository under the
   operator's config (`GIT_*` identity variables removed), recorded in
   `kv` `repo_identity:<repo>` at `archon repo add` and again at `archon
   repo set` (with no option, only that), which posts a feed line when it
   changed; a repository
   registered before this record existed has it taken at its first
   delivery. A `user.email` an agent writes into the repository later
   changes nothing. Any miss is a refusal that names the paths or commits.
   Under `attribution = "none"` the record's `pr.body` and the message of
   each such commit must also hold no line that starts, past space and
   emoji, with `Co-Authored-By:` or `Generated with`; the refusal quotes
   every one, and a retry of the item sends its stage back to remove them.
   A stacked run's branch must also hold every parent commit its stack
   recorded and has not seen merged (§8.8), checked here so that a missing
   parent pushes nothing and opens no pull request. The base is what
   `restack::target_base` reads from the stack (§8.8): the branch of the
   item's first open parent, the repository's base once every parent
   merged or closed, and the run variable `base_branch` for an item that is not stacked.

   **The fast check gate** (`ship::gate`) follows a proof, where the
   repository has a trusted fast check: the registry's `checks.fast`, or
   the file in the registered repository's `HEAD` commit, read with sealed
   git, while it equals, word for word, what the operator confirmed with
   `archon repo set --confirm-fast-check`. A command from
   the run's worktree never runs as the daemon. The units the change
   affects are read from `git diff` between its merge base with the base
   and `HEAD` (`repo::affected`, below) and substituted for the command's
   placeholders; a selecting command with no unit affected has nothing to
   run. The check runs off the executor's path in its own task, one at a
   time on the host: `sh -c` in the worktree with the item's
   `CARGO_TARGET_DIR`, in its own process group, killed with everything it
   started after 30 minutes or when its run ends; the last 16 KiB of each
   stream are kept. The delivery stays queued meanwhile, and the verdict,
   kept for the tree it checked, wakes the dispatcher. The worktree is then
   proved again, so a check that changed it is refused, before the verdict
   is read: a failed check refuses the item with the command, how it ended
   and the last lines of its output. Only once that proof held is a pass
   kept, by the tree id and the expanded command, in memory: a later
   delivery whose tree and expanded command match reuses it without
   running anything. A failure, or a pass whose proof failed, is never
   kept. Restarting archond forgets every pass and runs the check again.
3. **Push**, `pr` mode only: `git push --porcelain <origin url>
   <commit>:refs/heads/<branch>` of the checked commit, not the branch tip,
   run from the repository's shadow (§13.4), so no hook, filter or ssh
   command a run configured runs as the daemon. It is never forced. A
   branch `origin` holds with other commits is a refusal that says so; a
   rule or missing access on the remote is `BLOCKED:`. Pushing what
   `origin` has already succeeds.
4. **Find or open the pull request**: `gh pr list --head <branch> --state
   open --limit 20`. One open pull request is reused, and moved onto the base with
   `gh pr edit --base` when it is for another branch; none makes
   `gh pr create`; several are a refusal. After creating, the list is read
   again and only what GitHub lists counts, so a creation whose reply was
   lost is found, not repeated.

   **Onto an existing pull request** (`ship::existing`): an item queued
   `onto` one (frozen at enqueue) replaces steps 3 and 4. Its own commits
   are those past the frozen head, which the run branch must hold. Under
   a lock per pull request, `git ls-remote` reads the head branch's tip
   on `origin`: the frozen head is pushed onto by fast-forward as in
   step 3, with `--force-with-lease=refs/heads/<head>:<frozen>` so that
   `origin` refuses the update when its tip moved after that read; the
   checked commit itself means an earlier try pushed it, a tip the checked
   commit holds (merged into the branch after the freeze) is pushed onto
   the same way with the lease on that tip, and any other commit is a
   refusal naming both, never a force-push.
   `gh pr view` must then show the checked commit as the head of that open
   pull request; GitHub still showing a head the checked commit holds, as
   the frozen head or that tip, lags behind the push and is retried. Its
   title, body and base are left alone (an initiative links to it from
   its other members but never edits it or its draft state), and nothing
   is merged or owed auto-merge. The run ends with
   `SHIPPED: updated #<n> to <sha> (<url>)`.
   Before any push, `gh pr view` reads that pull request's state
   (`ship::rerouted`), and again under the per-pull-request lock; one
   found merged there or after the push is a failure tried again. Closed
   unmerged, delivery stops with a `BLOCKED:` error. If the branch had
   already received the commit when confirmation saw the closure, the error
   names that commit and branch.
   Merged, nothing is pushed to its head branch: the checked commit is
   delivered as a pull request of its own from the run branch into the
   merged one's base, as in steps 3 and 4. It and its screenshots are
   pushed only to `origin` as `insteadOf` rewrites it (a push-only
   `pushInsteadOf` is not followed), only when that is the repository
   holding the merged one, never a github.com repository of the same name
   when the merged one is on another host. `gh` must work on that
   repository, host, owner and name (`gh repo view`), before anything is
   pushed; the pull request is opened there by name (`--repo
   host/owner/name`), and one `gh` finds or opens in any other repository
   or on another host is a `BLOCKED:` error before it is retargeted,
   labelled or recorded. The listing must confirm the run branch, head repository
   and exact pushed commit, including after creation. The base must match
   after creating or retargeting the pull request. A push
   refused because the pull request merged
   meanwhile is tried again, and the retry takes this path. It must have
   merged at the frozen head and into the base it targeted when queued,
   and the base (fetched from `origin`) must hold that head or a squash or
   rebase of it a tree or patch proves (§8.8); anything else is a
   `BLOCKED:` error, decided before any shortcut. The checked commit is
   merged (never rebased): over the base's current head at their merge
   base when it holds the frozen head; over a squash or rebase as a
   refresh merges a child over its parent's landing (§8.8), then over what
   the base gained since; a change that had merged base commits newer than
   the frozen head is not merged over a landing but blocked. A conflict is
   a `BLOCKED:` error. When the
   repository has a trusted fast check and the merge changes the checked
   tree, delivery stops with a `BLOCKED:` error too, since that check
   passed on the checked tree only; with none, the merge is not checked
   again, as a refresh's merge done in place is not, and the pull request
   says so. An approval that inferred a fix must still match the rerouted
   commit before Archon can push it.
   Merges earlier tries pushed are built on only when each, from
   the oldest, is the merge a try makes again of the commit below it and
   the base commit it names: a new merge commit of those two parents with
   the same tree. A link whose try would have merged nothing, one side
   holding the other, is none. The body is the usual one, led by a line
   naming the merged
   pull request; a reused pull request keeps its owner’s text alongside the
   recorded technical detail. If both cannot fit, the body update is blocked. The risk section names it too, and the level never goes
   below its label. Its diff counts only what changed from the fetched base
   commit to the delivered head. Delivery fails for another try until GitHub shows that
   label and exactly the body this delivery wrote, whose risk section
   opens with that level and Archon's own line deciding it, which names
   the merged pull request; a body edited since, or one only quoting that
   line, does not count. Once the outcome is persisted, the run branch
   moves to that merge and the item's `onto` is dropped, again on a replay
   or a restart should a crash come between. A failed local update keeps
   the shipped receipt and retries the local step with backoff. Once the
   update succeeds, it is an ordinary item with
   its own pull request for refresh, merge, dependents and initiatives. A keyed
   enqueue replay still matches the original request and returns the current item.
   A replay uses the recorded intent even if the original PR link has since
   disappeared. New fingerprints distinguish an explicitly named intent from
   an inherited one. Older fingerprints compare the effective binding they stored.
   The branch moves only with a clean worktree under archond's worktrees
   directory; one a crash left holding the merge in both index and files
   has just its branch moved. The record stage's `commit` is the checked
   commit its review read, written as its full id whatever the stage's own
   spelling: a merge request carries that review to the delivered merge
   only as far as §18.6 proves it.
5. **Persist, then finish.** The `ShipOutcome` is written to `kv`
   `ship:<run>`, a pull request's URL to the record stage run's
   `structured.pr_url` and its identity (host, repository, number) to
   `run_pull_requests`, before the driver acts. Several runs may name one
   pull request. `on_shipped` then ends the
   run: `succeeded` with a last summary line `SHIPPED: <url> (commit <sha>)`
   or `SHIPPED: commit <sha> on the run branch`, or
   `failed{stage_id: "ship", error}`.
6. **Auto-merge**, when asked: it is owed, in `kv`
   `ship_automerge:<run>` (item, repository, pull request, tries, next
   try), written before the outcome. The coordination pass pays it with
   `gh pr merge --auto` and the first method `gh repo view` says the
   repository allows. A failure another try may pass waits 60 s, doubling
   up to an hour, eight tries in all; a refusal, or the last failure, is
   one blocker saying the pull request is delivered but will not merge by
   itself. Success is an outcome saying auto-merge is on and the pull
   request is not merged yet: delivered is never reported as merged.

**A repository's GitHub login.** `archon repo set NAME --gh-user LOGIN`
(operator only; `--gh-user ""` clears it) makes every `gh` call and push for
the repository run as that login rather than the daemon's own
(`gh_account`). For each call archond reads the token with `gh auth token
--hostname github.com --user LOGIN` and hands it only to that call's own
process:

- `gh` gets `GH_TOKEN` and `GH_HOST=github.com`, with every other token and
  host variable removed, so it cannot fall back to another account or send
  the token to another host.
- A push goes to `https://github.com/<owner>/<name>.git`, whatever form
  `origin` gives that repository in, with the sealed config of §13.4 (no
  operator credential helper, `insteadOf` or proxy). The token rides in an
  `Authorization` header scoped to `https://github.com/`, set through
  git's environment rather than its arguments, with redirects not followed.
- An `origin` that is not a github.com repository, or a login `gh` holds
  no token for, is `BLOCKED:` naming the login; nothing runs as the daemon
  instead.

The token is never logged, stored, put in a worktree or in archond's own
environment, nor shown in an error: what `gh` or git printed has it
replaced by `[token]`, and `Debug` of the token and of a daemon git command
hides it. Stage agents never see it, since they get no environment from
archond. The commit identity is still the recorded one of step 2. Fetches
and the GitHub watcher's replies keep the daemon's own login, and only
github.com is supported. `archon doctor` checks, for each repository with a
login, that `gh` holds its token, `origin` is on github.com and GitHub lets
the login push there.

A refusal is exact and final: the orchestrator reads what to change in the
item's failure and retries. A failure another try may pass (the network,
GitHub, a timeout: 180 s for the push, 60 s per `gh` call) leaves the plan
queued, and the sweep tries again after 15 s, doubling, five times in all
before the run fails with the last error. The failures so far and the next
try's time are kept in `kv` `ship_retry:<run>`, so a restart neither
retries at once nor grants five more tries.

While a run is delivering (its plan queued, a delivery in flight, or
`ship:<run>` recorded) a steer that would change its stages (`--abort`,
`--remove`, `--insert`, `--switch`) is refused; a note is not. A steer
that removes or passes over the record stage is refused unless another
stage that writes a ship record, or a `kind = "ship"` stage, remains:
otherwise the run would deliver nothing.

Delivery is safe to repeat. A daemon that restarts finds the run `running`
at its last stage; the resumed driver emits the same `Ship`, or, when
`ship:<run>` exists, replays that outcome (`record_ship`) and delivers
nothing. Recovery only queues the plan and the sweep delivers it, so
startup never waits on the network. A crash between the push and the
record repeats steps 2 to 4, which push nothing new and find the pull
request GitHub lists. `prune` deletes `ship:<run>` and `ship_retry:<run>`
once their run is terminal.

Delivered is not green. The item succeeds once its pull request is open;
archond does not wait for the repository's CI and does not repair a failing
check. `executor/pull_requests.rs` later reads only whether the pull request
merged, closed or had changes requested, for learning (§19). A red check is
the operator's to act on: a fix item, or `archon queue retry --append`,
which delivers into the same pull request (§6.1).

**Checks are watched, not waited for.** Each delivered pull request is owed
a look at its checks, in `kv` `ship_checks:<run>` (a later delivery into the
same pull request replaces it). The coordination pass reads `gh pr checks
<url> --json name,bucket,startedAt,link` two minutes after delivery, then
every ten minutes. A failing or cancelled GitHub Actions job is asked why
(`gh api repos/<owner>/<repo>/check-runs/<job>/annotations`, at most eight a
look; when all eight never started, neither did the rest, and a refused ask
leaves its check failed): GitHub's "The job was not started because …"
(billing, a spending limit) means the check never ran, and so does a check still queued, never
started, 30 minutes after delivery (no runner). Checks that ran and failed
are an outcome in the feed and a `pr_checks` event (`state: "failed"`),
told once. Checks that never started are a `pr_checks` event (`state:
"not_started"` with GitHub's reason), never reported as the change failing:
first a quiet one that joins the orchestrator's next turn, then, when they
are still not started 30 minutes later, a blocker and a waking one, told
once. A repository whose settings overlay holds `checks = "waived"` (§18.2)
gets the quiet event only, and the watch ends. No checks 30 minutes after
delivery is a quiet `pr_checks` event (`state: "absent"`) in either mode, never
a wake, and ends the watch. Passing checks or a day without an answer end it
quietly; a `gh` failure is logged and the next look tries again.

**Risk labels.** Every pull request archond opens or updates carries one
label, `risk: low`, `risk: medium` or `risk: high` (`archon_core::risk`),
and a section at the foot of its body between `<!-- archon-risk -->` and
`<!-- /archon-risk -->` (`archon_pipeline::risk::section`): what the level
means, then, folded in `<details>`, who settled it and why, and the diff,
areas, files, checks, review and label. The contract (§8.6) gives
the record stage the rubric and asks for the `risk` key above; a record
stage holding a review relays its reviewer's call as `risk.reviewer`, and a
review stage after it may return its own `risk` call. `risk::Proposal`
reads the record stage's result and `risk::Assessment::settle` decides:
the call of the latest review stage that passed after the record stage,
else the relayed one, stands over the proposal; without a valid proposal
the level is `high`, and a reviewer's call is kept only as evidence. The plan
carries the assessment, so a fix loop's new record replaces it.

**Summary and evidence.** Above the body's own text archond writes two more
sections it owns (`archon_pipeline::layout`): `<!-- archon-summary -->`,
which opens with `Risk level: <level>` and holds `pr.summary` under "What
changed", and `<!-- archon-evidence -->` (`archon_pipeline::evidence::section`).
The record's `pr.body` is the technical detail, under "Technical detail".
`layout::compose` removes every well-formed section it owns wherever it
sits, then writes summary and evidence on top and the risk section at the
foot, so a refresh, retry or `onto` delivery replaces each in place, never
twice, and the owner's text between them is kept. A marker counts only on a
line of its own, and an end marker pairs with the nearest start before it, so
a stray marker is left as text and takes nothing around it. Everything inside
a section (`layout::wrap`) and the record's text (`pr_text`) is defused
(`<!--` becomes `<! --`), so an agent's or a remote's text cannot end or
forge a section. `Evidence::read` validates at the boundary:
at most 10 entries of kind `screenshot` (`before`/`after`, an `https://`
link or a worktree-relative file under `.archon/evidence/` or
`.archon/reports/`), `table` (at most 8 columns and 25 rows of 120
characters) or `output` (at most 40 lines and 3000 characters a side), each
with a caption of 200 characters. An unknown kind, a local or absolute path,
a missing side or an entry past the cap is dropped and named, with why, under
"Not shown"; the legacy `risk.captures` links are shown as screenshots. With
nothing shown, the section says "No before/after evidence:" and the stage's
reason, or that it gave none. The section is capped at 16000 characters,
naming what it left out.

Screenshot files are hosted in the same repository, so a private one needs
no new credential (`executor::ship::evidence::host`). Each file is opened
only through the canonical worktree root (a symlink out of it is refused),
must be a PNG, JPEG, GIF or WebP by its magic bytes, at most 5 MiB, and all
of them at most 20 MiB. archond writes them, as `1.png`, `2.png`, …, into a
commit of their own in the shadow (a scratch index, the Archon identity and
a fixed date) and pushes it, never forced, through the same token or
`origin` push as the branch, to `refs/archon/evidence/<item>/<commit>`; the
links are `https://github.com/<owner>/<repo>/blob/<commit>/<n>.<ext>?raw=true`,
which GitHub serves to whoever may read the repository. The commit is never
on the run branch, and the ship refuses a branch whose commits carry
`.archon/evidence/`. A file that cannot be read or pushed is shown
as "The screenshot could not be attached: <why>", the summary line counts
it, and the delivery still succeeds. Evidence refs are not pruned; delete
one with `git push origin :refs/archon/evidence/<item>/<commit>`.

At delivery, `executor::ship::risk::label` reads the pull request's labels
and body (`gh pr view --json labels,body`), creates whichever of the three
labels the repository lacks (`gh label create` with a colour and the
level's meaning; it and `gh label list` name the pull request's own
repository with `--repo host/owner/name`, so no other one `gh` selects by
then gets them), sets the one label and removes other `risk:` labels,
hosts the evidence's screenshots, and rewrites only its own sections of the
body. The diff evidence is
`git diff --numstat` of the run's commits against the base it shipped to.
An `onto` delivery judged only the commits it added, so the label it applies
is never lower than the one the pull request had (`Assessment::onto`);
every other delivery, refreshes included, replaces it. A promotion of the
integration branch is labelled `high`, and `Promotion::risk` carries how
that went. A pull request a `kind = "ship"` agent opened is labelled once
`ship::verify` finds it, by the `risk` call in that agent's own result,
which its contract asks for; no diff is read for it. The level is stored on the item
(`QueueItem::risk`), and the run's summary gets a `RISK:` line before
`SHIPPED:`. Nothing reads the label back: merge, auto-merge, gates and
review counts are as without it. A pull request that cannot be read is not
labelled, and a refused step is told in the summary and the section; only
a failing store fails the delivery.

**A ship stage.** A pipeline may instead end in one `kind = "ship"` stage,
as every built-in did before archond shipped. Its agent delivers with git
and `gh` under the contract of §8.6, and in `pr` mode archond accepts its
completion only once `gh pr list` shows one open pull request for the run
branch, whose URL replaces the one the agent reported. Such a pipeline
declares no `[pipeline.ship]`, and it pays for an agent that reads the run
to do what archond does in seconds.

### 8.8 Stacking

An item queued after others (`depends_on`) starts after their successful
pipeline runs, including delivery; it does not wait for a merge.
`executor/start.rs` forks its branch from the first open
same-repository parent's branch and merges the other parents in. Whether a
dependency is a stack parent at all is decided when a run first starts on
the item's branch, from what the dependency's newest run recorded delivering
(`executor/dependency_kind.rs`), never from a failed lookup nor from how the
repository ships now: a pull request recorded for the run
(`run_pull_requests`) of an item with no `onto`, else its branch when it
delivered locally: `run_delivered:<run>`, which archond writes from its own
delivery outcome when the run finishes and keeps past that outcome's pruning,
says so, else the outcome itself while it is kept. A run finished before that
marker existed is read from its record passes: `no_change` claims with no ship
record delivered nothing, a ship record holding the `local_commit` archond's
local delivery wrote into it delivered the branch, and both together are
ambiguous, so nothing is decided from them; else the run's recorded ship mode,
`run_ship:<run>`, kept past its pruned variables, was `local`. A
`local_commit` an agent put in its own result never counts. When a run's older
variables were pruned and no delivery record settles the question, dispatch
asks for a fresh retry of the producer before starting the dependent. A dependency
that delivered nothing of its own (no ship, a `no_change` record, or commits
pushed `onto` another pull request) is an ordering dependency only: the
dependent forks from the base, and GitHub is not asked about the
dependency's branch. A delivery the dependent's mode cannot carry (an open
pull request while it ships locally, a local branch while it ships by pull
request) refuses its start with what to do, so it never starts from a base
without that change.

That decision is the branch's fork: `Store::insert_run_forked` writes the
parents (each with the run it forked from, that run's pull request, and a
merge conflict left for the agent) and `stack_fork:<item>` (the branch, and
the reviewed pull request the branch carries; `stack_fork:<item>@<branch>`
keeps each branch's own after a fresh retry, an older record kept under
its branch's key when a new one replaces it) in the transaction that
inserts the run, so a start that fails records nothing and no run is ever
recovered without its fork. Every later run on that branch keeps them, an
empty set included, whatever the parents delivered since, and restacking
follows the pull request each parent row recorded; a fresh retry's new
branch decides anew. A start on a recorded branch begins on the reviewed
pull request its fork started on, never one added since, and its agents are
told of that one. A retry on the same branch is refused, as a new fork
would be, when the repository's mode can no longer carry an open parent
that branch carries; GitHub is asked about that very pull request when
Archon has not seen it settle, and a settled one settles the row;
reconciliation never settles a row that carries a local delivery by a pull
request of its branch.

A fork is recorded only for a branch the start itself created
(`Worktree.forked`). A branch of the item's name that no run started on is
neither adopted nor deleted, since nothing says what it was forked from or
whose it is: the start is refused, saying to delete the branch or retry
`--fresh`. A start that gives up after creating its branch removes the
worktree it added, then deletes the branch only while it still names the
commit the start knows it at (`worktree::delete_created_branch`, one
compare-and-delete), so an ordinary retry forks it again. That commit is
never read back from the branch, nor left to git to read from the base's
name: the base is resolved once and `git worktree add -b` is given that
commit as its start point (`worktree::create_at`; `Worktree.forked`, while
`Worktree.base` keeps the name), so a base that moves meanwhile cannot
leave the branch elsewhere than recorded. It is moved on only by the start's own
merges of the other parents (`restack::owned_after`), each a
compare-and-swap from the commit it merged over. A merge that found another
writer's commit there ends what the start knows, and the branch is kept. A
daemon stopped
between creating a branch and recording its run leaves such a branch, with
its worktree; the next start says so rather than guess.

A new local fork over a dependency whose pull request merged is checked
once its worktree exists (`restack::require_landed`): the commit it checked
out, whatever base name that came from, must hold the pull request's head
as GitHub shows it, or a squash or rebase of it. The head is fetched from
`origin` by `refs/pull/<n>/head` when the repository lacks the object.
Otherwise the start is refused, and the branch it created removed.

An item's stack rows are those of the branch it forked last: a new fork
replaces them in the transaction that records it, while each branch keeps
its own fork record. So a fix starts only on the branch its owner's next
start takes, by the calculation dispatch makes from the owner's count of
fresh retries (`start::parents`): a fresh retry advances that count when it
is accepted, before a run or a fork exists on the new branch, and a run
with no branch, as a scratch pipeline's, says nothing of it. Recorded rows
are read only for the branch the item forked last
(`restack::recorded_rows`). A finished refresh or restack fix retried after
its owner was retried fresh is refused (`provenance::left_branch`), saying
to retry the owner and to refresh it once it has delivered, rather than
started on the branch the owner left under the rows of its new one. A
changed `worktrees.branch_prefix` moves every item's next start the same
way, so a fix of a branch made under the old prefix is refused too.

Reconciliation reads a pull request from GitHub with no lock held, and a
fresh start may fork the item anew meanwhile. So the base a pull request is
moved to is read with the rows that name it under the run-table and store
locks. An edit requires that the run whose pull request was read is still
the item's last and that dispatch has not admitted a start. The item is
then held against a new start (`gc::Collecting`)
until `gh pr edit --base` returns (`restack::held_base`).

Recorded or refused (`executor/provenance.rs`): a branch a run started on
that has no `stack_fork` record was forked before forks were recorded, and
nothing durable says which dependencies' commits it holds. Archon does not
reconstruct that from run times, saved bases or the item's current
dependencies. A start on such a branch is refused, naming `archon queue
retry <item> --fresh`, unless the item has no stack row and no
same-repository dependency: then it built on nothing and is retried with
no parents. A refresh or restack fix starts under the same checks as its
owner would on that branch (`restack::fix_parents`), so it is refused the
same way. A stack row kept from then pins no producing run, and the
pull request GitHub lists for its parent's branch now may be a later one:
reconciliation refuses the item before it settles or merges anything while
such a row is open, or shows a merged parent whose landing is still to be
merged over (`restack::refuse_unpinned`), and before it edits a pull
request's base (`restack::retarget`), raising that blocker once. Such a row
with nothing left to do, its parent landed or closed, raises nothing. A
refresh request is refused with the same advice before anything is merged
in place, when a row pins no run or the branch is unrecorded and may have
built on something (`provenance::require_proven`). Where the review
such a branch carries is asked for (the delivery hold, a refresh, a
restack, a child stacked on it), the answer is none only when no `review`
item is reachable through the same-repository dependencies and stack rows
of its item and of every item below, a refresh or restack fix among them
leading on to the item whose branch it worked on; otherwise the question
is refused with the same advice. Delivery then fails for good with that
blocker and pushes nothing, and an agent on the branch is told of no
reviewed pull request.

`get_item` (`ItemDetail.dependencies`) shows each dependency
of the current branch's fork as `stacks` (with its branch, the pull request
it forked from, and whether it merged or closed) or `waits`; before a run
started on the current branch, `undecided` for a dependency that may still
deliver one, `waits` for the rest, and only `waits` for a pipeline that
checks no branch out, or once the item's current run checked none out,
whatever its pipeline says now. For a branch forked before forks were
recorded it shows each stack row as `stacks` with no pull request, and
every other same-repository dependency as `unrecorded`. A passed `review`
item whose reviewed head a worktree item starts from shows as `stacks` on
that pull request. The review a branch carries is recorded with its fork:
the one it starts on, else the one the first stack parent's own fork
carries. The delivery hold reads that record, and a parent's older branch
carries what its own fork recorded. A refresh or restack fix is held by
the fork of the branch it works on. A parent
is open until its pull request merges or closes unmerged; one already
settled at the fork is no stack parent. `stacks` persists each parent's
item, branch, SHA, order and whether it merged or closed, and
`Store::stack_base(item)` returns the first open parent's branch and SHA,
or `None`. Cross-repository and scratch dependencies are no stack
parents. The `## Dependencies` section of the contract (§8.6,
`contract::dependency_rules`) names the base the branch was prepared from
and each dependency's item, branch and pull request as bounded JSON.

`restack::target_base` is the base a stacked change is for now: that first
open parent's branch, or the repository's base once every parent merged or
closed. Delivery (§8.7) proves the run against it and opens or moves the
pull request onto it, so a child ships onto its parent's branch.

`executor/restack.rs` reconciles persisted stacks in the coordination worker
(`executor/coordination.rs`), woken when an item finishes or an initiative
changes, and every 5 minutes for changes made outside Archon. GitHub and
merge maintenance never delay the admission of unrelated items. Only a
dependency that delivered a branch of its own is a stack parent: an `ask` or
errand, a run that needed no change or whose record stage a steer removed,
and an `onto` delivery have no branch to stack on.

A pass asks GitHub once per repository, `gh pr list --state open --limit
1000`, and looks up with `gh pr list --head <branch> --state all` only a
branch the listing lacks. A pull request found merged or closed is kept in
`kv` `pr_settled:<host>/<owner>/<name>#<number>` and never asked about
again, so a pass over settled stacks makes no GitHub call. A run's branch
stands for the pull request the run recorded: when the branch now carries
another, the run's is shown by its number, and a refresh of it is refused
as it is no longer open. The pull requests
of finished runs, which learning watches, are read from the same listing
every 10 minutes, but by number: one it lacks is shown with `gh pr view
<url>`, so a newer pull request of the same branch never stands in for a
run's.

A merged or closed parent has the child's pull request moved with `gh pr
edit --base` to the next open parent or the repository's base, and is never
merged into the child again. A closed parent stays closed for good: its pull
request is settled, so a reopening is not seen, and the child stays where it
moved. Commits a
parent gains later are merged into the child's branch and pushed: never
rebased or force-pushed. The merge is `git merge-tree --write-tree` and
`commit-tree` in the repository's shadow (§13.4), made by the repository's
recorded identity or `Archon <archon@localhost>`; the branch then moves
with `update-ref`, and a worktree it is checked out in, which must be
archond's and clean, moves with it (`read-tree -m -u`, undone if the
branch moved meanwhile). A parent head another checkout pushed is fetched
into the shadow, not the operator's repository. A conflict writes nothing
and atomically queues one fix item on the child's branch and worktree,
whose brief names the parent commit to `git merge` and the conflicting
paths, under the child's validated pipeline and policy. The fix and its
item never run at once: the fix waits while the item runs, the item is not
started or retried while its fix is unfinished, and a dependency section
asks an agent to merge only a parent commit its branch lacks.

A parent squash- or rebase-merged leaves the base holding its content under
commits of its own, which conflict with the child's copy of the parent's.
Once no parent of a delivered, succeeded child is open, `executor/landed.rs`
looks, for each merged parent whose `stacks` row has no `landed` commit, in
the base head (`origin`'s, fetched, in `pr` mode) past its merge base with
the parent head for a landing (`worktree/landed.rs`): a first-parent commit
with the parent head's tree, else the newest commit with the patch id of the
parent's whole change (a squash, matched against a commit no ref names with
the head's tree over the merge base), else the newest commit matching one
of the parent's own whose history matches every other (a rebase). Patch ids
only point at it: it is a landing only when merging the parent head into it
over their merge base changes nothing, so it holds the parent's whole change.
The child's branch, which must hold the parent head, is merged with that
commit as if it forked at the parent head: over a commit of the same tree,
re-checked, with its own tree (`merge -s ours`); otherwise `merge-tree
--merge-base=<virtual base>`, the parent head merged with the branch's and
the landing's best common commits (all of them, after criss-cross merges)
and with each other merged parent head the branch holds whose whole change
the landing holds, so another parent's change a later landing carries is not
new to the child (a file it deleted stays deleted); a conflict building that
base is the merge's conflict. With no landing proven (the base changed more
than the parent) the base head is merged as git would. Either merge is
written, moved and pushed as above, never forced, and a landing the branch
holds but its pull request's head lacks is pushed again; a conflict writes
nothing and is one blocker naming `refresh_item`, not a fix item. The base
head is then recorded as `landed`, so each parent is restacked once, and a
row from before `landed` existed is restacked at the next pass. A child
still running when its parent merges is not merged into while agents work in
its worktree: the parent is recorded merged, and the child is restacked at
the first pass after it is delivered. Merging a parent through Archon wakes
the coordination worker.

Each stack and each initiative is maintained on its own: one whose pass
fails is recorded in `kv` `coordination_blocker:<stack|initiative>:<id>`
and the pass goes on to the next. A failure is one blocker, told once; a
GitHub or network failure only after three passes in a row. The record
goes once the subject passes again.

### 8.9 Initiatives

An initiative groups 1 to 16 member items, one per change in a repository,
under a shared contract of at most 2 KiB. `[limits] initiative_members`
(up to 64) and `initiative_contract_bytes` (up to 16 KiB) raise these;
`archon mcp` refuses only what exceeds those ceilings, and `archond` the
configured limits. `enqueue_initiative` validates
every member as an enqueue (`handlers/initiatives.rs::prepare_member`: its
pipeline, model plan and `autonomy` knobs under the repository's ceiling)
before one transaction inserts the initiative and all its items. A repeated
idempotency key returns the original initiative, and different input under
that key is refused. `after` holds indices of earlier members, so the
dependency graph is acyclic; members in one repository stack (§8.8). The
member agents see each sibling's repository, branch, pull request and state
as JSON, with branch names and URLs filtered before they enter another
contract. `update_initiative` appends to the contract (`contract_append`)
or replaces it (`contract`), stores the result and sends the whole new
contract to the members' running leads under durable message keys; the
coordination worker retries what is undelivered. A replacement with the
same text changes nothing.

An initiative moves `open → shipping → done`, or to `failed` or
`cancelled`. The first delivered pull request starts `shipping`, and every
member passing completes it. A member that fails or is cancelled fails the
initiative and holds the queued members. Cancelling stops the unfinished
members and keeps successful work and pull requests. A retry needs a failed
or cancelled initiative with no active member, queues its failed, cancelled
and blocked members again together on their branches, keeps the successful
ones and starts a new notification cycle. A member's own retry is held
while its initiative is failed or cancelled.

`executor/initiative_ship.rs::record` is called by delivery (§8.7) for a
member. It stores the verified pull request URL and replaces a marked
"Part of …" section in each member's pull request body with links to its
siblings. An atomic initiative's members are forced to `merge = manual` (a
member asking for `auto` is refused at enqueue), their pull requests are
opened with `gh pr create --draft`, and once every member passed the
coordination worker readies each with `gh pr ready`. Every write to GitHub
is idempotent and replayed from stored state after a restart.

A member's finish posts its outcome to the feed and wakes nobody (§5.4).
A terminal initiative pushes one `initiative_finished` trigger per cycle,
whose durable receipt is committed in the same transaction as the trigger
outbox, so a failed member reaches the orchestrator through its
initiative.

## 9. Configuration

`$ARCHON_CONFIG_DIR|~/.config/archon/config.toml`. Every field is optional,
and the example below shows the defaults. Unknown keys are an error, so typos
cannot silently disable limits. `archon setup` writes the file with every
key commented out when there is none, and never touches one that exists.
No other file in that directory configures Archon: an `archon.toml` from
before 1.0 is not read, `archon doctor` warns about it, and `archond` posts
one notice for it as it starts (`kv.legacy_config_told`), naming the file
that is read.

```toml
[aether]
mode = "dedicated"             # Archon's own aetherd (§4.7); "shared" = the operator's
# Shared mode only (refused in dedicated mode):
# socket = "/run/user/1000/aether/aetherd.sock"  # unset: Aether's own resolution (§4.1)
# address = "127.0.0.1:7777"   # TCP instead of the socket
token_env = "AETHER_TOKEN"     # env var holding the TCP token

[orchestrator]
model = "claude-code/claude-opus-5-5"
effort = "high"
name = "Archon"
# instructions_file = "~/.config/archon/orchestrator.md"  # appended to the built-in prompt
trigger_coalesce_ms = 2000
wake_on_success = true         # false: a routine success waits for its next turn (§5.4)
validate_before_handoff = true # false: a user-facing build is relayed without validation

[models]
allow = []                     # e.g. ["claude-code/claude-opus-5-5"]; [] = any
deny = []
# max_effort = "high"          # unset: x_high; else low|medium|high|x_high|max
# max_default_tier = "strong"  # the highest tier a default picks; a plan may name any
provider_weights = {}          # e.g. { "claude-code" = 7, codex = 3 }; {} = orchestrator's provider
# default_provider_weight = 1  # a provider the table omits; 0 never routes to it
# reserve_percent = { orchestrator = 15, interactive = 10 }   # quota stages leave; global only
interactive_providers = []     # providers also used by hand; they keep the interactive reserve
effort_sizing = true           # false: 1.6.3's effort rules and reviewer floors; global only
# sizer_max_effort = "x_high"  # unset: the sizer only lowers; set: it may raise default efforts; global only

[limits]
budgets_enabled = true         # false: no dollar budget is enforced; spend still recorded
max_parallel_agents = 8
max_per_repo = 0
max_active_runs = 0
budget_usd_per_item = 0.0
budget_usd_daily = 0.0
budget_usd_total = 0.0
count_estimated_cost = true    # budgets count API-equivalent estimates, e.g. Codex usage
infra_retries = 1
min_free_gb = 10               # hold dispatch below this much free disk; 0 = off
max_delegation_depth = 2       # delegations below a stage agent or the orchestrator; 1..=4
peer_messaging = true          # false: a lead's contract omits the peer-messaging offer
max_stage_timeout_minutes = 1440  # deprecated: bounds an item's stage_timeouts, which stop nothing; 1..=43200
max_agent_messages = 20        # counted message_orchestrator calls per agent; questions exempt; 1..=200
clarification_timeout_minutes = 30 # unanswered clarification fallback; 1..=43200
initiative_members = 16        # 1..=64
initiative_contract_bytes = 2048  # 1..=16384
[limits.per_pipeline]          # name = max running stage agents
# adaptive = 3

[dispatcher]
tick_secs = 15

[chat]
show_progress = false          # no effect: `archon log` shows progress
history = 30                   # no effect: chat replays what the phone shows

[worktrees]
# root = "/srv/archon/worktrees"  # unset: <data>/worktrees
branch_prefix = "archon/"
keep_on_success = false
auto_gc = true                 # archond's own worktree gc passes (§13.2)
gc_after = "7d"                # remove a finished run's worktrees after this
cache_after = "1h"             # delete their build caches after this
cache_dirs = []                # e.g. ["target", "node_modules"]; [] = all git ignores

[lavish]
enabled = "auto"               # auto | on | off
binary = "lavish-axi"

[github]
binary = "gh"                  # posts github_reply comments (docs/github-watcher.md)

[autonomy.default]             # knobs an item gets unless it names others (§18)
review = "standard"            # strict | standard | none
proposal = "off"               # lavish | off
report = "off"                 # before-pr | with-pr | off
merge = "manual"               # manual | auto
tools = "guarded"              # guarded | yolo; also the orchestrator's (§18.4)

[autonomy.max]                 # the ceiling; the daemon refuses anything above it
review = "none"
proposal = "off"
report = "off"
merge = "manual"               # "auto" lets items merge their own PRs
tools = "yolo"

[learning]                     # §19
enabled = true                 # false: no outcomes, learned defaults, lessons or distillation
distill_every = 20             # new outcomes of a repository per distillation errand
distill_daily_budget_usd = 3.0  # global UTC daily reservation
explore_rate = 0.1             # share of items that try a cheaper choice; 0..0.1
```

Per-repository `<repo>/.archon/config.toml`:

```toml
[repo]
ship = "pr"                    # default for `archon repo add` when --ship is omitted
base_branch = "main"
default_pipeline = "adaptive"

[limits]
max_per_repo = 2               # may only lower the global value

[models]
allow = ["claude-code/claude-opus-5-5"]   # intersected with the global allowlist

[pipelines]
disabled = ["performance"]

[autonomy.max]                 # may only lower the ceiling; [autonomy.default] likewise
tools = "guarded"
```

Per-repository verification tiers, committed in `<repo>/.archon/repo.toml` so
every machine reads the same values. `archon repo set --integration-branch`,
`--release-branch`, `--fast-check`, `--full-check` and `--release-hook` set them in the registry,
whose values win field by field (an empty value clears one):

```toml
integration_branch = "next"    # items fork from origin/next; their PRs target it
release_branch = "main"        # the default; next is created from it when missing

[checks]
fast = "cargo clippy {packages:-p} && cargo test {packages:-p}" # run before every commit
full = "make ci"               # the contract forbids it: it runs off the item's path
release = "make tag"           # runs once `archon promote` merged into the release branch
```

`{packages}` in the fast check becomes the units the change affects, and
`{packages:-p}` becomes `-p <unit>` for each (`repo::affected`). In a Cargo
workspace a unit is a crate: those whose files the change touches and every
workspace crate depending on them through a path or `workspace = true`
dependency; path dependencies under the root are members, as Cargo makes
them. Member patterns take Cargo's `*`, `?` and `[...]`; a `**` pattern, or
a member without a `Cargo.toml`, refuses the selection rather than skip the
crates it would hold. Elsewhere it is a changed top-level directory. A unit is substituted
only when it is a plain name (letters, digits, `_`, `-`, `.`, `+`, not
leading `-` or `.`), which no shell context can read as code or an option;
any other unit refuses the check. A change to a root manifest or lockfile
(`Cargo.toml`, `Cargo.lock`, `package.json`, …), a toolchain pin, the
`Makefile`, or a file under `.github/`, `.cargo/` or `.archon/` affects every
unit. Each stage agent's contract names the command for the change as
committed when it starts and the rule for its final change; archond runs it
again at delivery (§8.7) when it is trusted: the registry's, or the file's
once the operator confirmed its exact text with `archon repo set
--confirm-fast-check '<command>'`, until the file changes. The file is read
from the registered repository's `HEAD` commit: an untracked or uncommitted
copy neither confirms nor stops a check.

An item whose pull request is for an integration branch gets the Checks
section even where the repository names no check
(`executor::fast_check::integration_target`): its target is the branch new
work forks from (the integration branch, else the base branch) and not the
release branch, which must exist unless `integration_branch` names the
target. The contract then tells it to run fast checks through the
repository's CI slot script (format, lint, and the tests of what it
touches), to run the full suite only for a release pull request, release
preparation or a brief that asks, to report its fast checks' tree, and to
have reviewers read that evidence rather than rerun the full suite. A release or stacked change keeps the
default checks.

`archond` verifies the integration branch off the items' path
(`archon_daemon::integration`): one worker reads each branch's head every
`[integration] poll_every` (fetched from `origin` in `pr` mode) and, after
`batch_merges` merges or `idle_after` without one, verifies it by the
commit's GitHub check runs when CI covers it, else by `checks.full` in a
daemon-owned checkout sealed as the mirrors are (§13.3), trusted as the fast
check is: the registry's, or the committed file's while it equals what the
operator confirmed with `archon repo set --confirm-full-check`. Full runs take the
host's build slot, an in-process mutex plus an exclusive `flock` on
`[integration] slot_lock`, so they never overlap across daemons; the run's
process group is killed before the slot is released, even when the daemon
drops the run. A red head is bisected over the first-parent commits since
the last green one, the unfinished bound kept in `bisecting` so a restart or
a waiting probe resumes it, and no fix is queued before it ends; the
culprit, the failing excerpt and the fix item (one per red head, none while
one is open, idempotency key `integration-fix-<repo>-<head>`) are kept in
the store's `integration_<repo>` key, and `status` reports each branch.

`promote` (`archon promote`, the `promote` tool; one at a time per daemon)
reads both branches' heads from `origin` afresh and refuses unless the saved
state holds a green verdict on that exact integration head. It opens or
reuses the integration branch's pull request onto the release branch and
merges it with `gh pr merge --match-head-commit <head> --merge`, a merge
commit so the integration branch can fast-forward: it is pushed to the
release branch's new head, never forced, and the verdict is carried to the
merge commit when its tree is the verified one. The operator's socket call
merges; an agent's merges only under `grant_merge`, else it stops at the
pull request with a blocker notification. `checks.release` then runs in the
integration checkout at the merge commit (where the verified head entered the
release branch's first-parent line, never a release commit that landed after
it), under the build slot, trusted as
`checks.full` is but resolved at that moment: the registry's as it stands
then, or the file the merge commit holds while it equals what the operator
confirmed with `archon repo set --confirm-release-check`, never the
registered checkout's `HEAD`.

Precedence for repository settings: registry flags from `archon repo add` or
`archon repo set`, then `.archon/config.toml`, then global defaults.
**Only the operator can raise an autonomy ceiling**, through the global
`[autonomy] max` or the registry (`archon repo set --autonomy-max`). A
repository file cannot opt itself into merging or anything else (§18.2).

Paths: `ARCHON_CONFIG_DIR` (`config.toml`, `pipelines/`, and in dedicated
mode the instance's `aether/`), `ARCHON_DATA_DIR` (store `archon.db`,
`worktrees/`, `orchestrator/`, `reports/`, `logs/`, and in dedicated mode
`aether/` and `aetherd-start.lock`) and `ARCHON_SOCKET`
(`$XDG_RUNTIME_DIR/archon/archond.sock`; the instance's `aetherd.sock` sits
beside it).

One `archond` per data directory: before it opens the store, `archond` takes
an exclusive `flock` on `<data>/data.lock` and writes its pid and socket
into it, and holds it until it exits (`archon_queue::DataLock`). The socket's
own lock (`archond.sock.lock`) keeps two daemons off one socket; this one
keeps two daemons on different sockets off one store, and the one turned
away names the holder's pid and socket. `Store::open`, used by tests and
tools, takes the same lock shared, and so does `archon gc --offline` before
its read-only open, so such a user and `archond` exclude each other. Other
read-only opens (`Store::open_read_only`, as offline `archon lessons` uses)
take no lock.

The three overrides move together. When some of them point away from their
defaults and some do not (a private `ARCHON_CONFIG_DIR` and `ARCHON_SOCKET`
over the default data directory, say), an `archond` started there would
serve one setup's store under another's name, so nothing starts one
implicitly: the CLI's and `archon mcp`'s autostart refuse with the variables
named, `archon gc` does not collect offline, reads add a note, and
`archon doctor` warns (`archon_core::paths::partial_override`). `archon
daemon stop`, `daemon restart`, `daemon upgrade`, `archon aether stop` and
the restart `archon update` runs refuse there too and stop nothing, since the daemons they would reach may be
another setup's. Before Archon's own aetherd is stopped, the Aether instance
id it names must be the one archond last linked to (`aether_instance_id` in
the store); a mismatch is refused, and where either is unknown the stop goes
ahead with a warning. An explicit `archon daemon run`, foreground or
`--detach`, still starts and warns.

Commands that only read connect to a running `archond` and never start it or
Archon's `aetherd`; without one they fail with ``archond is not running
(start it with `archon daemon start`)``. Commands that change something,
the TUI and the chat start both as before and say so on stderr, naming the
data directory and socket (`crates/archon/src/connect.rs`). `archon mcp`
follows the same rule per tool call (`Request::is_read_only`): a read-only
call, or the reconnect before one, only connects.

Locations are compared where the filesystem leads them: symlinks and `..`
are resolved, through the nearest existing ancestor for a path not created
yet, so a symlink to a default directory is that default.

Paths in `config.toml` (`[aether] socket`, `[orchestrator]
instructions_file`, `[worktrees] root`) are resolved when the file is read,
never against a process's working directory: a leading `~/` expands to the
home directory, and any other relative path is relative to the directory
holding `config.toml`. `~user/` is refused. `archon daemon start` and
autostart run the detached archond in the data directory, and hand it
`ARCHON_CONFIG_DIR`, `ARCHON_DATA_DIR` and `ARCHON_SOCKET` as absolute
paths resolved where the command ran, so a relative override keeps its
meaning there. A foreground `archon daemon run` stays in the directory it
was started in.

## 10. The Archon daemon protocol

This protocol mirrors Aether's so both are debugged the same way. It is
defined in `archon_core::protocol` and served by `archon-daemon`.

- Unix socket at mode 0600, NDJSON, 16 MiB frame cap.
- Client frame: `{"req":N, "cmd":"<snake_case>", ...}`. The first frame must
  be `hello {protocol_version: 6, client: "archon-cli"|"archon-mcp"|"archon-bench"}`.
- Server frames: `{"frame":"reply","id":N,"result":{"Ok":{"reply":…,"data":…}}|{"Err":{"code":…,"message":…}}}`
  and `{"frame":"feed","sub":S,"item":FeedItem}`.
- `ClientKind` is recorded per connection. The socket's file mode is the
  security boundary. `ClientKind` guards against mistakes, not attacks.
  Every `Request::is_operator_only()` request (`Say`, `Answer`,
  `RepoUpdate`, a `RepoAdd` with `auto_merge`, a hard pause, `MergeItem`,
  the `archon learning` mutations, ...) is refused for `archon-mcp`, and
  inside a `ForAgent` from any client. `RecordChatAnswer` is not one of them: it is the
  orchestrator's, checked by caller identity, and cannot answer a gate (§5.2).
  Nor is `RequestMerge`: only the orchestrator may send it, and it merges
  only on the operator's answer or a repository's `grant_merge` (§18.6).
- `ForAgent {caller, request}` carries a tool call `archon mcp` forwards
  for the agent Aether named as making it. `archond` authorizes the caller
  and applies the inner request as one step (§11). A request from
  `archon-mcp` that changes Archon and comes without this wrapper is an
  unnamed call. It wraps no operator-only request and no second `ForAgent`.
  The `archon` CLI wraps every request but `hello` and `subscribe_feed` the
  same way when it runs in an Aether engine child whose environment names
  its agent (`AETHER_ENGINE_AGENT`), so an agent's shell gets that agent's
  rules. In an engine child that names no agent (`AETHER_ENGINE_RUN` alone)
  it sends only `Read` requests. Its forwarded calls never show that Aether
  names callers (§11). The variables are the agent's to unset, so this is
  defence in depth, not a boundary ([SECURITY.md](../SECURITY.md)).
- `Tracked {request_id, idempotency_key?, request}` carries one change
  under the `req_…` id `archon mcp` gave it, inside any `ForAgent`, and
  `RequestStatus {request}` reads what became of it (§11.1). Neither wraps
  a read, the other or a `ForAgent`. Protocol 21 added both; an older
  archond is refused at hello.
- The CLI takes an item id or its start. A whole id is sent as it is; a
  start goes to `ResolveItem {prefix}` first, which `archond` answers from
  one indexed range query: the one item, `not_found`, or `invalid_argument`
  naming the items the start matches. `ListItemSummaries` is `ListItems`
  with each item's live stage, spend and newest `pr_url`, for
  `archon queue list`.
- A clearable setting in a patch (`RepoPatch.base_branch` and
  `default_pipeline`) is a `Clearable`: `"keep"` (the default when absent),
  `"clear"`, or `{"set":value}`. `archon repo set --base ""` or
  `--pipeline ""` sends `"clear"`. `RepoPatch.grant_merge` is a plain
  optional bool: absent keeps the setting.
- Protocol 12 added `MergeItem`, `RequestMerge`, `Reply::Merge` and
  `grant_merge`; an older archond is refused at hello. Protocol 14 added
  `RepoPatch.attribution` (`"none"` or `"item-id"`), a plain option like
  `grant_merge`. Protocol 15 added `RepoPatch.gh_user`, a `Clearable`
  GitHub login. Protocol 17 added `RepoPatch.merge_waive_checks`, a plain
  option holding the whole list.
- Protocol 24 is the unified frontend's wire (docs/vnext/CONTRACTS.md
  §1.3). `archon-web` may still say hello at 23; every other client must
  match exactly. `welcome` names the oldest version accepted and the
  features served, and a request whose feature is not served answers
  `unavailable`. `archon schema` prints the protocol as a JSON Schema, and
  a test keeps the committed `crates/archon-core/protocol.schema.json` current.

The command set is `archon_core::protocol::Request`, and every variant is
documented there. Reply kinds are `archon_core::protocol::Reply`. Error codes
are `ErrorCode`. A store failure (`ArchonError::Store`, or `DiskFull` when
SQLite reports a full disk) is `internal` on the wire, and its message says
`store: disk full: ...` in the second case. Inside `archond`,
`ArchonError::is_store()` covers both: every worker stops on one (§16).

## 11. MCP tool surface

`archon mcp` implements MCP over stdio (JSON-RPC 2.0, protocol revision
`2025-06-18`): `initialize`, `notifications/initialized`, `tools/list`,
`tools/call` and `ping`. Each tool maps to one `Request`. Results are returned
as `content: [{type:"text", text:<compact human summary>}]` plus
`structuredContent: <Reply data>`. Daemon errors become `isError: true`
results whose text is the daemon's message. The model sees the error and can
correct itself.

`initialize`, `ping` and `tools/list` are answered as soon as their line is
read. Tool calls run concurrently, at most 64 at once; one more gets a busy
tool error at once and is not started. Each call must finish within 15 s of
the moment its line was read, daemon autostart included, so a slow call
cannot push the calls behind it past Aether's 20 s MCP timeout. Responses
carry their request's id and may leave in a different order than the
requests. `notifications/cancelled` is only logged: the call still ends
within its 15 s. A change that runs out of its 15 s answers `pending:
req_…` instead (§11.1); a read answers a tool error. When stdin closes, the
calls in flight are answered before the server exits.

Every message, in either direction, is one line of at most 4 MiB, because
Aether treats a longer one as a dead server. Request ids may be at most 256
bytes serialized; a longer id is refused (`-32600`, id `null`). A JSON-RPC
error message is cut at 4 KiB and a tool error's text at 16 KiB, ending in
`… [truncated from N bytes]`, so quoted input cannot overflow a response. A
tool result that would not fit becomes a tool error suggesting `limit`, and
any other response that would not fit becomes error `-32603` under the same
id.

Every tool that changes Archon acts for the orchestrator, and the agents it
delegates to inherit its tool exposure (§4.4). So a mutating tool other than
`message_orchestrator` and a stage's own `publish_artifact` and
`submit_verdict` answers only the current orchestrator, and `archond` is the
one that decides:

- `archon mcp` wraps such a call as `ForAgent { caller, request }` (§10),
  with the agent Aether named on the call (`send_caller_meta = true`, §5.5),
  and sends it bare when Aether named none. It asks nobody first: there is
  one request, inside the call's 15 s.
- `archond` compares the caller with `kv.orchestrator_agent` while it holds
  the supervisor's authority lock for reading, and keeps holding it until
  the request has been applied. Every path that puts another agent in charge
  takes that lock for writing, so the orchestrator is not replaced between
  the check and the change, and a call does not land for an agent that has
  just stopped being the orchestrator. The answer comes from the store; no
  Aether round trip is made.
- Anyone else is refused with what Archon's records say it is and what to
  do instead: a replaced orchestrator (stop), a stage agent
  (`message_orchestrator`), a delegated agent of an item or of the
  orchestrator (finish and report to its parent), or an agent Archon does
  not know. That last one covers the moment after Aether restarted the
  orchestrator into a new agent and before `archond` adopted it: the text
  says to call once more in a few seconds.
- Read-only tools answer any caller.

**When Aether names no caller.** A registration written before Archon
required `send_caller_meta`, or an `aetherd` that started before the line
was added, sends calls without it. Refusing them all would lock an operator
out of an orchestrator that an upgrade had just broken; forwarding them all
would let a delegated agent change Archon. So `archond` forwards an unnamed
mutating call only when the orchestrator in charge is one it has seen to be
unable to delegate natively (`kv.orchestrator_sole_caller`, recorded from the
agent's own config when it takes charge): then no agent of Archon's can
be the caller but that orchestrator. In shared mode another agent of the
operator's own daemon also sees these tools and is not told apart until
callers are named, as before this check existed. Otherwise the call is
refused with the fix. The first unnamed call
sets `kv.mcp_callers_unnamed` and posts one `Blocker`; while it is set,
every new orchestrator generation is created without `delegate`, with a
note in its instructions saying why. A named call from the orchestrator,
a read as much as a change, clears it, says so in the feed, and the next
generation delegates again: only a registration that names callers sends
one, so the key follows the registration in force and not the last change
the orchestrator happened to make. An unnamed call after that is judged as
the first was and sets the key again.
An orchestrator created by a release before delegation has no `delegate`
either, so an upgraded install keeps working before anything is repaired.

In dedicated mode the registration is Archon's own file and is repaired
without the operator (§4.7). In shared mode Archon never edits the
operator's Aether config: `archon doctor` fails the registration check with
the line to add, and the notice above says to restart that `aetherd`.

This guards against an agent queueing or cancelling work it was not asked
to; it is not a security boundary, since any process of the operator's user
can reach the socket (§5.5).

| Tool | Arguments | Request |
| --- | --- | --- |
| `list_pipelines` | `{repo?, pipeline?}`: a line per pipeline, or the one named in full | `ListPipelines` |
| `list_repos` | `{}` | `RepoList` |
| `model_policy` | `{repo?}` | `ModelPolicy` |
| `register_repo` | `{path, name?, ship?, base_branch?, default_pipeline?}` | `RepoAdd` (never raises a ceiling) |
| `enqueue` | `{repo?, pipeline?, title, brief, priority?, depends_on?, onto?, tags?, model_plan?, model_reasons?, budget_usd?, stage_timeouts?, deadline?, idempotency_key?, autonomy?, origin?}` | `Enqueue` |
| `list_queue` | `{states?, repo?, pipeline?, tag?, limit?}` | `ListItems` |
| `get_item` | `{item}` | `GetItem` (stage summaries and errors clipped at 1500 characters, naming `get_stage`, and the run unless it is the latest) |
| `get_stage` | `{item, run?, stage?, attempt?, slot?, offset?, limit?}` | `GetStage` |
| `update_item` | `{item, priority?, model_plan?, model_reasons?, tags?, add_depends_on?, budget_usd?, stage_timeouts?, deadline?, brief_append?}` | `UpdateItem` (not after success; on a running item `model_plan` and `brief_append` are steered into its run, §6.6; neither while dispatching) |
| `steer_item` | `{item, note?, stage?, model?, effort?, budget_usd?, stage_timeouts?, extend_minutes?, abort_stage?, then?: retry\|skip\|goto, goto?, insert_stage?: {stage, from?, after?}, switch_pipeline?}` | `SteerItem` (§6.6; at least one change) |
| `enqueue_initiative` | `{title, contract, atomic?, members: [{repo, brief, title?, pipeline?, model_plan?, autonomy?, after?}], idempotency_key?}` | `EnqueueInitiative` (§8.9; members validated as enqueues, created together) |
| `update_initiative` | `{initiative, contract_append \| contract}` | `UpdateInitiative` (§8.9) |
| `cancel_item` | `{item, reason?}` | `CancelItem` |
| `retry_item` | `{item, model_plan?, model_reasons?, fresh?, brief_append?}` | `RetryItem` (§13: `fresh` starts again from the base branch) |
| `refresh_item` | `{item, model_plan?, model_reasons?, stage_timeouts?}` | `RefreshItem` (§13: a finished item's base, fetched from `origin`, merged into the same branch and pull request) |
| `queue_status` | `{}` | `Status` |
| `model_evidence` | `{repo?, pipeline?, stage?, since?}` | `ModelEvidence` (30 local days by default; stage attempt observations, at most 60 groups) |
| `cost_report` | `{since?, until?, by?: day\|repo\|pipeline\|model\|provider\|item\|stage\|effort}` | `CostReport` (§5.3) |
| `pause` / `resume` | `{scope: "global"\|"repo"\|"pipeline", name?}` | `Pause` / `Resume` |
| `notify` | `{kind: question\|decision\|blocker\|outcome\|progress, text, item?}` | `Notify` |
| `clear_notifications` | `{item?, all?}` | `ClearNotifications` (resolves the blockers archond posted for the item in Aether's notification center, or every open blocker and outcome with `all`; archond also does so itself when the item is steered, answered or finished) |
| `ask_operator` | `{text, item?, options?}` | `AskOperator` (Aether's caller identity, when sent, is stored as the question's asker; §5.2) |
| `record_chat_answer` | `{question, answer}` | `RecordChatAnswer` (the orchestrator only, and only `ask_operator` questions it asked itself; §5.2) |
| `withdraw_question` | `{question, reason}` | `WithdrawQuestion` (the orchestrator only, and only `ask_operator` questions; §5.2) |
| `publish_report` | `{title, path (.html or .htm), item?}` | `PublishReport` |
| `autonomy_policy` | `{repo?}` | `Autonomy` |
| `set_directive` | `{text, expires_in_hours?}` | `SetDirective` |
| `clear_directive` | `{directive?, all?}` | `ClearDirective` |
| `watch_repo` | `{repo, interval_minutes?, remove?}` | `WatchRepo` (a registered repository with a github.com `origin` only; the GitHub sync walks its open pull requests with one conditional `GET` per page of 100 per interval, at least 5 minutes, and two count `GET`s for each pull request that is new or moved, all within the pass's request budget; it compares the walk with the stored snapshot and raises a `github_watch` trigger, `operator: false`, only on a new or first-seen pull request, head, review request, comment or review; eventually consistent, with the limits in `docs/vnext/ARCHITECTURE.md` §f; it inherits the registration's trust, as registering stays the operator's (the orchestrator only on the operator's word, never GitHub's) and the watch never registers; refused through GitHub-borne authority; removing the repository drops it) |
| `github_reply` | `{repository, number, body}` | `GithubReply` (Archon's watched repositories only; see `docs/github-watcher.md`) |
| `record_lesson` | `{kind: routing\|practice\|pitfall\|pipeline, text, repo?, pipeline?, item?}` | `RecordLesson` (§19; active at once, advice only) |
| `request_merge` | `{item, reason?}` | `RequestMerge` (the orchestrator only, for the operator's own request; archond asks the operator to confirm unless `grant_merge` covers it; §18.6) |
| `request_status` | `{request}` | `RequestStatus` (§11.1; the caller's own changes only) |
| `submit_verdict` | `{summary, structured?, restating?}` | `SubmitVerdict` (a running stage's agent checks its verdict or required review and ship records; `structured` is an object; verdicts answer `accepted`, `restate`, or `final`; §8.6) |

`refresh_item`, `retry_item`, `steer_item`, `update_item`, `cancel_item`,
`notify`, `github_reply`, `request_merge` and `message_orchestrator` also
take `idempotency_key?` (§11.1), beside the arguments above.

`get_stage` reads the item's latest run, or the one `run` names; attempts
restart at 1 in each run. Without `stage` it lists every
stage run: stage, attempt, slot, model, state, verdict and cost. With
`stage` it shows each matching stage run's error, whole summary and
`structured` result pretty-printed as JSON: the latest attempt unless
`attempt` names one, every fan-out slot unless `slot` names one. That output
is never clipped. It comes in pages of `limit` characters (default 20000, at
most 100000) from `offset`, and a page that is not the last ends by naming
the call for the next, run included. `attempt`, `slot`, `offset` and `limit`
need `stage`. An unknown item, a run of another item, a stage that has not
run, or a missing attempt or slot is `NotFound`, naming what exists. A result
over the MCP message limit is refused with a hint for the tool called: for
`get_stage`, a smaller `limit`, `offset` and `slot`.

`model_plan` is `{"<stage-id>": [{"model":"provider/model","effort":"high"}, …]}`;
`effort` may be left out (stage default, see "Effort").
It is optional at `enqueue`, whole or per stage: Archon fills the stages it
leaves out (§7.4), and the item shows the filled plan.
`model_reasons` is an optional `{"<stage-id>": "one-line reason"}` object,
with at most 300 Unicode characters per reason. Unknown stage ids are Invalid
and list valid ids. It belongs to the item, not `ModelChoice` or executed stage
choices. `enqueue`, `update_item` and `retry_item` accept it; provided reasons
replace the recorded object. Replacing `model_plan` without reasons clears old
reasons; omitting both preserves them. Old items and clients have no reasons.
`get_item` and the CLI item view show supplied reasons beside plan choices.
`autonomy` is `{"review"?, "proposal"?, "report"?, "merge"?, "tools"?}` (§18.1).
`origin` is the GitHub thread `{"repository":"owner/name","number":N}` a
request came from; the item's `item_finished` event carries it back.
`model` accepts the `provider/model` string or Aether's
`{provider, model}` object, and `effort` accepts `xhigh` for `x_high`. The
advertised schemas say exactly this: a test validates accepted arguments
against each schema, and checks that arguments the schema refuses are refused.

### 11.1 Tracked changes and `request_status`

A change can take effect after its call timed out: the 15 s budget ends the
call, not the work in `archond`. So `archon mcp` sends every change as
`Tracked` under a new `req_…` id (`archon_core::tracked`), and a change it
gets no answer to in time comes back as a result, not an error, whose text
starts `pending: req_…` (`structuredContent: {pending, tool,
idempotency_key}`), followed by the tool's own advice on checking it.

- `archond` registers a tracked change in memory when it reads it, before
  recovery, standby or the caller check can refuse it, and records its
  outcome in `tracked_requests` (store migration 16) when it ends: the
  reply when applied, the error when refused or failed.
- `request_status {request}` answers from memory while the change runs,
  then from the store: `pending`, `applied` with the change's reply,
  `failed` with its error, or `interrupted` when `archond` stopped while it
  ran. A caller sees only its own requests (by Aether agent id, or none);
  any other id is `not_found`.
- With `idempotency_key` (1-128 bytes of printable ASCII, one of the nine
  keyed tools of §11) the change is claimed in the store before it runs,
  scoped by caller, command and key. A repeat with the same key and the
  same arguments, compared as canonical JSON, runs nothing: an applied
  change returns its first reply, a pending, failed or interrupted one its
  status. The same key with other arguments is refused (`invalid_argument`,
  naming the first request), and nothing is changed. A failed change keeps
  its failure; a new key tries again.
- At start `archond` marks what was left pending `interrupted`. The prune
  pass (§16) deletes finished requests 24 h after they started; a pending
  one is never pruned. An unkeyed change's outcome is written once, when it
  ends, so one interrupted by a restart is not found afterwards.
- When the store refuses to record an outcome (a full disk), the caller
  gets the store's error, which says whether the change itself was applied
  or failed, and `archond` keeps that outcome in memory: `request_status`
  and a repeat under the key report it. Each prune pass writes the kept
  outcomes again and forgets those the store now holds. A restart before
  that loses them and marks a keyed request left pending `interrupted`.
- Memory holds at most 128 tracked requests, running or kept
  (`tracked::HELD_MAX`). A change past that is refused (`unavailable`)
  before it runs, so nothing kept is dropped.
- A refusal by recovery or standby is not recorded, so the key stays free
  for the retry the refusal asks for.
- `RequestStatus` is a read and is served in standby too, so a caller can
  learn what became of a change made before the disk filled.

## 12. Operator chat and filtering

`archon chat` opens a line-oriented chat. It is not a TUI, and it works over
SSH and in pipes; it is also what a bare `archon` opens where the TUI cannot
run (§4.7).

**One conversation.** The orchestrator's Aether transcript is the only
record of the operator conversation. The TUI's `/focus`, `archon chat` and
the phone app show the same entries: the transcript's important ones, in
order, with the same markdown text.

- `archond` appends each of its own posts there, as an important post
  (`append_note{important:true}`, Aether feature `conversation`). That covers
  notices, `ask_operator` questions, answers, reports, item outcomes, gates,
  merges, stage messages, `System` lines, authority changes and command results. The
  `transcript posts` link worker reads them from the feed in seq order and
  keeps its cursor in kv `transcript_posted_seq`. A post waits, and so do the
  ones after it, while Aether is away or lacks posts, no orchestrator exists,
  or an append fails. Only a post Aether refuses as invalid is skipped (and
  logged). Delivery is at least once: `append_note` takes no idempotency key,
  so a crash between the append and the cursor write posts that item again.
  Progress goes as a plain note, which the focused views leave out. Operator
  lines, orchestrator replies and the orchestrator's own `ask_user` questions
  are not posted again, because they are already in the transcript; that skip
  and its cursor write are made under the supervisor's steady lock, so a
  successor without the question gets it posted. An operator line archond runs
  itself and never sends to Aether (`FeedEntry::Operator{local:true}`: an
  `OperatorCommand` from `archon chat` or the phone, a socket settings change)
  is posted once as `**Operator:** <line>`, which `archon chat` and the phone
  take as the echo of a line they sent. Every answer is posted. `archon chat` sends
  `/answer`, `/merge` and the other host commands as `OperatorCommand`, as the
  phone's chat does, so both post the same lines. A command's result line (§18.6)
  is a feed `System` entry where aetherd keeps posts, so it is posted in
  order like the rest. When the store opens on the first start, the cursor is
  set to the feed's end before anything writes. Older lines stay readable in
  `archon log` and `FeedHistory`.
- `Conversation{after, before, limit, wait}` reads one page of the current
  orchestrator's conversation through `get_conversation{important_only:true}`.
  The cursor is Aether's event seq, which is global, so it carries across an
  orchestrator restart. With `wait` (and `after`), the read holds for up to
  20 s until the conversation grows (a pump event or a post), then returns
  what follows the cursor; with nothing new it returns an empty page whose
  `to_seq` is the cursor.
- On open, `archon chat` reads the newest page (200 events), as the phone
  does, and prints all its entries. It then waits for what follows. A line it sent is
  not printed again when it comes back.
- Input lines are sent with `Say`. Slash commands: `/answer <n> <text>`, `/questions`, `/status`, `/queue [state …]`,
  `/item <id>`, `/merge <id> [--ignore-checks]` (§18.6), `/pause`,
  `/resume`, `/help`, `/quit`. An operator gate's
  question (§18.3) reads `/answer 3 yes`, `/answer 3 <feedback>` or
  `/answer 3 reject`. `/a` is no longer a command: archon chat and archond
  answer it with "use /answer". The commands besides `/image`, `/help`
  and `/quit` come from one list, `archon_core::operator_commands`.
  Question numbers are archond's permanent ones (§5.2).
- Text that agents or repositories wrote (feed entries, questions and their
  options, item titles and briefs, errors, gate notes) is printed without
  terminal controls: C0/C1 control characters (ESC among them) and bidi
  overrides are removed, and one-line fields have their line breaks turned into
  spaces. `--json` output is unchanged.

The feed is `archond`'s durable record and the outbox of its posts.
`archon log` reads it. A `FeedEntry` is created only by:

| Source | Feed entry | Posted to the conversation |
| --- | --- | --- |
| Operator `Say` | `Operator` | no: the line itself is in the transcript |
| Final assistant text of an orchestrator turn, recorded by an older Archon | `Orchestrator` | no: kept for `archon log` |
| `notify(kind)` | `Notification` | yes except `progress` |
| `ask_operator`, `question.asked` (orchestrator or stage agent) | `Question` | yes, except an orchestrator's `ask_user` |
| An answer | `Answer`, with `via` when it did not come through Archon's own surfaces: `chat_command` (the operator's `/answer` in the orchestrator's Aether chat) or `chat_reply` (recorded by the orchestrator with `record_chat_answer`); §5.2 | yes |
| Item terminal state | `Notification{Blocker}` if operator action is needed, otherwise `Notification{Outcome}` | yes |
| Blocked item, budget hit, policy violation, `BLOCKED:` stage | `Notification{Blocker}` | yes |
| Daemon lifecycle (orchestrator restarted, Aether reconnected) | `System` | yes |

**Commands typed in Aether.** A whole-message command the operator types
in the orchestrator's chat is handled once per Aether event. The seqs already
handled are kept in kv `chat_reply_state`, so a replay after a restart does
not apply a command twice. Tool calls and thinking are
never shown in the focused views. `archon log` shows the whole feed, and
Aether's full TUI view shows the whole transcript. `archon log --item <id>` keeps the entries about one item (its
notices, questions and their answers, reports), `--kind` keeps some kinds
(`operator`, `orchestrator`, `question`, `answer`, `decision`, `blocker`,
`outcome`, `progress`, `report`, `system`), paging back through
`FeedHistory` until `--limit` entries match, and `--follow` then
subscribes after the newest entry read and prints each new match (one JSON
object per line under `--json`). As the orchestrator's replies are in the
conversation, `--kind orchestrator` first prints a line on stderr that points
to `archon chat`.

## 13. Repositories and worktrees

- `archon repo add <path> [--name N] [--ship pr|local]
  [--base B] [--pipeline P] [--auto-merge]`. The path is canonicalized and
  must be a git top-level. The name defaults to the directory name and must
  pass `Repo::valid_name`. `--auto-merge` sets the repository's autonomy
  ceiling to `merge=auto`; `archon repo set --autonomy-max <knob=value,…>`
  replaces that ceiling later (§18.2).
- Worktree per pipeline run:
  `<worktrees.root>/<repo>/<item-id>` on branch
  `<branch_prefix><item-short>-<slug(title)>`, created with
  `git -C <repo> worktree add -b <branch> <path> <base>`, checked out
  through the shadow (§13.4). The base is the integration branch of the
  repository's tiers, else `repo.base_branch`, or the repo's current `HEAD`
  commit. A missing integration branch is first created from the release
  branch: pushed to `origin` in `pr` mode (a `decision` in the item's feed),
  as the repository's GitHub login when it has one, else made locally. In
  `pr` mode a new
  branch forks from `origin`'s head of the base, fetched through the shadow
  just before (`ls-remote`, then the objects), with
  `refs/remotes/origin/<base>` moved to it. The operator's local base branch
  is then fast-forwarded to it when it is strictly behind (#341), as it is
  again at each mirror refresh (§13.3), so the mirrors follow the fresh base:
  by `update-ref` with its old value when no work tree has it checked out,
  else by `git merge --ff-only` in that work tree, only when it holds no
  change to a tracked file and no untracked or ignored file where the move
  writes, and is still on the base at the old commit just before the merge.
  A base that is ahead or diverged, being rebased or bisected, or checked
  out with such a change stays where it is, and the
  operator hears why once (a `decision`); nothing is reset, rebased, stashed
  or forced. A repository without `origin` forks from
  the local base silently; a fetch that fails forks from it with a warning
  (a `decision` in the item's feed), and `refresh_item` can merge the newer
  base in later. The run's `base_branch` stays the branch name, and its
  `base_commit` records the fork, which prompts diff against.
  **Uncommitted changes in the operator's checkout are not included**, unlike
  Aether's isolated-delegation snapshot.
- `workspace = "repo-readonly"` runs the stage in a snapshot, never in the
  operator's checkout: a detached worktree of the repository's current
  `HEAD` commit at `<worktrees.root>/<repo>/<item-id>/snapshot`, added with
  `git -C <repo> worktree add --detach`. Like any worktree, it leaves out
  uncommitted changes. Nothing in it is kept. When the run ends, whether it
  succeeded, failed or was cancelled, the daemon proves it is the worktree
  git registered there (never a symlink, nor reached through a symlinked
  item directory), removes it with `git worktree remove --force --force`,
  and removes the item directory once empty. A start that gives up after
  adding it removes it too, and a snapshot an earlier run of the item left
  behind is removed the same way before the next run adds a fresh one, or
  a `worktree` run adds its worktree in the item directory. The prompt still forbids edits, which is not
  enforced (§17), but what the agent writes lands in the snapshot. Without
  a repository the stage runs in scratch. `scratch` runs in
  `<data>/scratch/<item-id>`.
- Retries reuse the run's worktree when it still exists (the fix loop wants
  prior work). An item retry creates a fresh run but keeps the item's
  worktree and branch, because the worktree path is keyed by item: the new
  run starts from the prior attempt's work, committed or not. If `archon gc`
  removed the worktree, it is added again on the kept branch.
- A fresh retry (`retry_item {fresh: true}`, `archon queue retry --fresh`)
  starts the item again from the base branch's current head instead. Nothing
  is committed or discarded: the old run worktree (`<item>`, or a team run's
  `<item>/main`) is moved aside unentered, as a role's is (§13.1), to
  `<worktrees>/<repo>/.set-aside/<item-id>-<n>` (a team run's to
  `<item>/.set-aside/main-<n>`), with its git directory under
  `<common>/archon-set-aside/`, and the progress feed says where. The next
  run forks a new branch, `<old branch>-fresh<n>`, where `n` counts the
  item's fresh retries (`QueueItem.fresh_retries`); the old branch, its
  commits, the remote and any pull request open from it are left as they
  are. Shipping never forces a push, so the fresh run opens a new pull request
  and the old one should be closed by the orchestrator or the operator. A
  plain retry after a fresh one stays on the fresh branch. The retry is
  refused, and nothing moves, when the new branch already exists or the
  pipeline has no repo worktree (`scratch`, `repo-readonly`), and, with
  `unavailable`, while a worktree gc pass is collecting the item. Worktree
  gc (§13.2) collects what a fresh retry set aside with the item's
  worktree: a team run's `main` with the team root, a flat item's
  `.set-aside/<item-id>-<n>` and its git directory on the run worktree's
  cutoff, even when a shipped run already removed that worktree. That is
  `worktrees.gc_after` (default 7d) after the item's last run, with no check
  for uncommitted changes, which `archon queue retry --fresh`, `retry_item`
  and the progress note say.
- A refresh (`refresh_item`, `archon queue refresh <id>`) brings a finished
  item's branch up to its base once the base moved on or its pull request
  conflicts. It never rebases or force-pushes: archond fetches the base's
  head (`origin`'s in `pr` mode, else the local branch) and queues a new
  item, titled `Refresh <item> onto <base>`, that runs the owner's pipeline
  on the owner's branch and worktree like a restack fix (§8.8). Proposal and
  report are always off; merge and tools are retained. The owner's
  model plan, model reasons and stage timeouts are not: the refresh takes the
  `model_plan`, `model_reasons` and `stage_timeouts` the request gives, shaped
  and checked as in `enqueue`, the stage defaults within model policy for the
  rest, and `[limits] refresh_stage_timeout_minutes` (default 30) for every
  stage the request gives no timeout. The plan is validated before enqueue.
  Its brief asks for the merge only: resolve, keep the checks green, change
  nothing else and report other findings as follow-ups; the owner's brief
  follows as quoted, read-only context. When the branch head it merges into
  is the commit a succeeded item on the branch (the owner or a fix of it)
  shipped as its ship record, which its review gate held (every ship record
  of that run naming the same commit and the head's own tree, the item owing
  a review and no agent ship stage having run, and the run's verified review
  naming that commit and tree), and the
  pipeline hands in a ship record archond delivers (`[pipeline.ship]`, never
  an agent's own ship stage), Archon records
  that head, previews the merge with `git merge-tree` and sets the refresh's
  review level from it: `none` for a clean merge or one conflicting only in
  changelogs or in top-level or `docs/` prose (`.md`, `.markdown`, `.rst`,
  `.adoc`) and raster images, never scripts, configuration or SVG, where that
  review stands;
  `standard` (one reviewer) for a code conflict, unless the owner's level is
  `none`. A read from the recorded head (the merge's first parent) covers the
  whole refresh, so its reviewer reads the resolution
  (`git show --remerge-diff`) and later commits only. Any other branch head
  (a failed or cancelled owner, or commits no review passed) keeps the
  owner's level, read whole from the base. A refresh whose review was
  dropped fails at its record stage if the branch changed code beyond git's
  own merge: each merge's remerge diff and every other new commit, side
  branches merged in included, must touch only those prose files (a rename
  counts as both its paths), and none may be an octopus merge, whose
  resolution git does not show; the checked `HEAD` must also be the ship
  record's commit and tree, the tree archond delivers. The brief names the review scope the refresh
  got: the resolution from the recorded head, or the whole change. A run's
  verified review is what archond itself held at the review gate: when a
  stage owing reviewers passes it, archond records the branch head the
  counted passes were held to and that commit's tree (`kv`
  `run_review:<run>`; a later pass of the run replaces it). A stage's own
  review claim never counts, so a run whose ship stage owed no reviewer
  (`performance`, `refactor`: their review is a stage of its own) or that
  was recorded before archond kept this has none, and a refresh of its
  branch keeps the owner's level. A refresh whose branch
  already holds the base commit when it is dispatched (merged in after it
  was queued) is cancelled at once, before any run, saying there was nothing
  to merge.
  The run's base branch is retained separately from expiring prompt templates;
  older runs with neither use the repository's configured base, or require
  `archon repo set` when none is configured. Its agent
  merges that commit with `git merge`, resolves conflicts, commits and runs
  the checks; a review it owes covers the merge's resolution (or, as before,
  the change from the new merge base: the review fork of §8.2 counts
  `origin`'s base), and it delivers into the same pull request. Delivery refuses until the branch
  holds the fetched commit. A refresh is refused for an item that is not
  finished, is itself a fix, is stacked on an unmerged parent, has a
  restack fix or refresh pending, whose branch already holds the base head,
  or (delivered in `pr` mode) whose pull request merged or closed. Asking
  again for the same base commit returns the refresh already queued. A
  merged parent the base holds as a squash or rebase is first merged into
  the branch over its landing, in place and pushed (§8.8); when that leaves
  the branch holding the base head, the owner item is returned and nothing
  is queued. A conflicting landing is left to the queued refresh.
  An `onto` item that is not delivered yet (typically failed because another
  delivery moved its pull request's head) is refreshed from that head, not the
  repository base: archond fetches `origin`'s head branch of the pull request,
  the refresh merges it, and the refresh's frozen head is the merged commit, so
  delivery fast-forwards the pull request from it and review coverage starts
  there. One whose branch already holds the pull request's moved head (an
  operator merged it in) instead has that head recorded as its frozen head,
  in place, and the owner item is returned: its next ship is a
  fast-forward from it. A delivered `onto` item is still refused.
- A brief amendment (`brief_append` on `retry_item` or `update_item`, a
  `note` on `steer_item`, `archon queue retry --append`) is appended to the
  brief under a dated `## Amendment (<UTC time>)` heading, so every later
  stage prompt carries it, and a progress note records it against the item.
  A running item's live agents are sent it (§6.6); only an item that is
  dispatching is refused.
- Cleanup: after `succeeded` with a completed ship-kind stage in the run's
  frozen pipeline, repository ship mode `pr`, and when
  `keep_on_success = false`, the worktree's build caches are deleted
  (as gc reclaims them, §13.2), then the worktree is
  removed with `git worktree remove`, never forced, and the branch is
  kept. A removal that fails, for a stray untracked file say, is reported
  in the feed with the space the deleted caches freed. Successful runs that
  shipped nothing, failed runs and cancelled runs keep their workspace for
  inspection until normal gc retention. Read-only snapshots remain disposable.
  Worktree gc (§13.2) deletes
  what finished runs keep: their caches after an hour, the worktrees after
  a week.
- A start that gives up after it added a worktree (the pipeline refuses the
  plan, the item was cancelled meanwhile, or its run cannot be inserted)
  removes that worktree, since no run row leads `archon gc` to it. A
  worktree the start reused from an earlier run is kept, and a removal that
  fails is reported in the feed.

### 13.1 Team stage layout

A pipeline with a `team` stage lays each run out one level deeper, so the
role worktrees sit beside the run worktree and never inside it:

```
<worktrees.root>/<repo>/<item-id>/            run node scope (PipelineRun.team_root)
  main/                                       run worktree, run branch
  <stage>-<role>/                             one per role, <run branch>--<role>-<run8>-a<attempt>
```

`<run8>` is the tail of the run id. Every run of an item shares the run
branch and the `<item-id>` directory, and its attempts start at 1 again, so
the run id keeps a retried item off an earlier run's worker branches.

Pipelines without a team stage keep the flat `<item-id>` worktree, and a
team pipeline refuses an `<item-id>` that holds one, and the other way
round; so does an `<item-id>` that still holds a role's worktree after
the run worktree was removed.

A role controls its worktree, `.git` file included, and a work stage the
run worktree. Before the daemon runs git in either
(`worktree::team::identity`), it proves the directory is the worktree git
registered there, so its commits, switches and merges never land in the
operator's checkout or another worktree:

- the directory is not a symlink, and its `.git` is a plain gitfile, not a
  symlink or a directory;
- git's top level there is the directory itself, so git never walks up
  into an enclosing repository;
- `--git-common-dir` is the common git directory of the item's registered
  repository, so git config a role planted elsewhere is never read;
- `--git-dir` is an administrative directory `<common>/worktrees/<name>`,
  never the common directory itself (a gitfile naming the operator's
  `.git`), and its `gitdir` file, absolute or relative, names this
  directory's `.git` (not `main`'s or another role's).

The top level and both git directories come from one `git rev-parse
--path-format=absolute --show-toplevel --git-common-dir --git-dir`; output
other than three lines (a path with a newline) is refused.

A check that fails is an error: a role's slot fails, or the merge fails
the run, before any git that writes runs.

`status`, `diff` and `add` recurse into populated submodules and run the
filters their git config names, so a repository a role made inside its
worktree and registered as a gitlink could run any command as the daemon.
Before any such git (`worktree::team::submodules`), the daemon lists the
gitlinks in the index (`ls-files --stage`, which enters nothing), at every
nesting level up to 8, and refuses a populated one whose path is a
symlink, whose `.git` is a directory or symlink, whose gitfile names a git
directory outside `<common>/modules/` and `<common>/worktrees/<name>/modules/`
(where `git submodule` keeps them), or from which git finds another work
tree. In a role's worktree at the merge this is `Refused`, naming the
submodules. At the role's next attempt such a worktree is not switched,
since saving what it left would enter them: it is renamed, unentered, to
`<item-id>/.set-aside/<stage>-<role>-<n>` (the first free `<n>`), and
its administrative directory `<common>/worktrees/<name>` is renamed to
`<common>/archon-set-aside/<name>-<n>`, out of git's list of worktrees,
rather than removed: it holds the worktree's index and reflogs and, in
`modules/`, the git directories of submodules the role added with `git
submodule add`, with any commit made only inside them. Git gives the
fresh worktree the same administrative name, so nothing kept may name
it: the gitfiles of the worktree's submodules, the ones git must not
enter included, that named a git directory in it are pointed at where
each is kept (so git works in them as before); every submodule git
directory under the moved `modules/`, at any depth, has its
`core.worktree` pointed at the same place in the kept worktree, or
removed when it named anything outside the worktree; and the worktree's
own gitfile is removed. The kept worktree gets no `.git`, deliberately:
one would make any git run there apply the config and filters a role
planted. The notice gives the operator `git --git-dir=<kept git dir>
--work-tree=<kept worktree> status` to run once they have checked its
submodules' config. `.set-aside` and `archon-set-aside` must be real
directories: when either is a symlink or a file, nothing is moved and
the slot fails. The administrative directory is moved first and
the gitfiles changed before the worktree is moved: a crash in between
leaves a directory at the role's path git cannot use, and the next
attempt fails with an error until the operator moves it, while the
daemon's log already names both destinations. A lock (`git worktree
lock`) moves with it. A fresh worktree is added in its place, and the
move is posted to the run's progress. Every file stays for the operator
to inspect and remove; its commits stay on its branch, or, from a
detached `HEAD`, under `refs/archon/saved/<commit>`. Objects only the
moved index or a per-worktree ref reach are no longer kept from `git
gc`. `archon gc` removes both once the item is terminal and older than
its cutoff (§13.2). An item directory holding
only `.set-aside` still counts as a team run's. A worktree whose `HEAD`
names a reference with no commit (a role ran `git symbolic-ref`) is moved
aside the same way, since what it left belongs to no commit and cannot be
saved; the notice says so. When adding the fresh worktree then fails,
the error still carries the notice, so the operator learns where the old
one went. An infra
retry of the same attempt keeps the worktree as it is, as no git that
enters a submodule runs then. In the run worktree it is an error as
above. Unmerged files are read from the index (`ls-files --unmerged`),
never with `diff`.

The repository's common git directory is the operator's and trusted:
git reads its config for every command, the operator's own included. A
role can still write config git reads there, as `git config` does from
its worktree; so can it for a submodule it added with `git submodule
add`, whose git directory and config are under
`<common>/worktrees/<name>/modules/` (`git -C sub config filter.x.clean
<cmd>`, run when `status` enters the submodule). The submodule check
keeps out repositories git never registered, not config written through
git: a role's git config is trusted like the repository's, and a role
that must not be is to be isolated from the repository by other means.

`HEAD` is read with `symbolic-ref`, never `rev-parse --abbrev-ref`, which
says `heads/<name>` when a tag has the branch's name; a `HEAD` pointed at
a tag or another ref counts as a branch not the role's. Roles fork from
`refs/heads/<run branch>`, never from a tag of that name.

Every git the daemon runs has
`core.fsmonitor=false`, `core.hooksPath=/dev/null`, no signing
(`commit.gpgSign=false`, `tag.gpgSign=false`, `gpg.program=/bin/false`) and
`hook.<name>.enabled=false` for every hook the config defines (§13.4): `worktree add`, `switch`,
`update-ref`, the `--quit`s and the daemon's commits and merges run no
repository hook, which a role could have committed where `core.hooksPath`
looks. A team's merges and status still read the repository's config, so
a filter or merge driver it names runs there (§13.4). Paths are
read NUL-terminated (`-z`), so names with spaces at either end or a
newline are listed exactly; a name that is not UTF-8 is shown lossily
and never fails the merge.

- **Workers.** Before a slot's agent is issued, the executor makes the
  role's worktree ready (`worktree::team::ensure_worker`). An infra retry
  finds the attempt's branch and reuses the worktree as it is. An existing
  branch not checked out there is reused only when the run branch is an
  ancestor of it (`merge-base --is-ancestor`); otherwise it is not this
  run's and the slot fails. Otherwise
  the branch is new and forks from the run branch's `HEAD`: the worktree is
  added, or an existing one (an earlier attempt's, or an earlier run's)
  switches to it, unless it holds submodules git must not enter or its
  `HEAD` names no commit, when it is moved aside as above. A role's
  worktree deleted by hand is still registered in git; rather than `git
  worktree remove`, which deletes its administrative directory with the
  submodule git directories in `modules/`, that directory is moved to
  `<common>/archon-set-aside/<name>-<n>` with every `core.worktree` under
  its `modules/` removed, a detached `HEAD` named
  `refs/archon/saved/<commit>`, and the move posted to the run's progress
  (`KeptWork::Orphaned`). First, an operation it left in progress (rebase, `am`,
  cherry-pick, revert, bisect, merge) is ended with its `--quit` (`bisect
  reset HEAD`), which keeps files, index and `HEAD`. Then anything it left
  uncommitted, untracked files included, is committed as
  `archon: save uncommitted work left on <branch>`: onto what it had
  checked out when that is a worker branch of the same role
  (`team::worker_branch_role`) or a detached `HEAD`. Any other branch (the
  operator's `main`, another role's) never moves: `HEAD` is first detached
  from it with `update-ref --no-deref`, which keeps files and index. A
  detached `HEAD` is named `refs/archon/saved/<commit>` so gc keeps it.
  That work is kept but never merged. A git failure fails the slot like a
  spawn refused by Aether. The worktree is made ready only while the spawn
  is unsent (`ParentBinding::Pending`): once its request may have reached
  Aether (a lost reply, a crash), its agent may be live there, so a
  re-issue sends the stored request and leaves the worktree alone.
- **Roster.** Once every role of the attempt has an agent (the latest
  stage run of each slot), each running role is sent one roster with
  Archon's note (`send_note`): every role's name, agent id, worktree and branch
  (`executor::roster`). Its version is 1 plus the number of agents
  replaced in the attempt, derived from the persisted stage runs, and
  `kv.team_roster:<stage run>` records the last version a stage run
  received. A replacement's spawn and every sweep deliver what is owed,
  so a new version reaches every live role, and a role that finished
  gets none. Each send is keyed `roster:<stage run>:v<version>`, so a
  retry after a crash or a lost reply is delivered once. An unreachable
  Aether leaves it owed for the next sweep; an agent Aether no longer
  knows, or a refusal (posted to the run's progress), marks it sent.
  Records of settled stage runs are pruned.
- **Sibling cancel.** When the driver cancels a failed role's live
  siblings (§6.4), the executor persists each as `cancelled` with the
  reason, stores `kv.sibling_stop:<stage run>` (agent and reason) in the
  same store lock, and posts one progress line naming the cancelled
  roles and why. The agent's `cancel` follows outside the lock; the key
  is deleted once Aether confirms, no longer knows the agent, or refuses,
  and kept for the next sweep when Aether is unreachable, so a crash or
  an outage only delays the stop. When the decision is `Finish`, the run's
  own stop cancels the agents.
- **Committed run worktree.** Roles fork from the run branch's last commit,
  so a fork is refused while the run worktree has uncommitted changes to
  tracked files, naming them. The slot fails, and the files reach the
  `on_fail` target as `{{feedback}}`. The contract of every work stage of a
  team pipeline tells it to commit on the run branch.
- **Budget.** Each slot's Archon grant is the item's remaining budget
  divided by the number of roles, read when that slot is reserved. The grant
  becomes an Aether `cost_budget` only for a cost-reporting model (§5.3). An
  infra replacement gets the failed slot's grant less what it
  spent (capped by the remainder), and none when that is used up, since
  the siblings still hold their shares.
- **Merge.** When every slot completed, the driver emits
  `MergeTeam(MergePlan)`. The executor queues it (`RunTable.merges`), runs
  git without holding a lock, then persists the outcome in
  `kv.team_merge:<run>:<stage>:<attempt>` before the driver acts on it. The
  merge checks that the run worktree has the run branch checked out,
  aborts a merge a crash left in progress, and refuses uncommitted tracked
  changes. It settles each role's worktree: one with another branch
  checked out, unmerged files or an operation in progress is recorded as
  `Refused { role, reason }` before anything merges. Otherwise what the
  role left uncommitted is committed onto its branch as
  `archon: commit the work role <role> left uncommitted`, only when
  something is staged, and never untracked nested repositories (which
  `add --all` would commit as gitlinks with no `.gitmodules`). What git
  still reports changed then (a nested repository, or changes inside a
  submodule's tracked files; a submodule holding only untracked files,
  such as build output, is ignored) cannot reach the branch, so it is
  `Refused` too. Then it runs
  `git merge --no-ff` of each role's branch in `roles` order, skipping any branch already an ancestor of `HEAD`
  (`merge-base --is-ancestor`). The daemon commits these merges itself:
  with no hook enabled, so no repository hook runs in the daemon, and as
  `Archon <archon@localhost>` only when git has no identity configured.
- **Conflict.** A conflicting merge is aborted with `git merge --abort` and
  recorded as `Conflict { role, files }`; the driver fails the stage with
  the files as `{{feedback}}` for its `on_fail` target, or fails the run.
  A `Refused` outcome does the same with its reason. Untracked files in the
  run worktree that a role's branch adds, or that are in the way of a file
  or directory it adds, are reported as a conflict before git is asked to
  merge over them. Roles merged before the conflict stay on the run
  branch. The feedback lists every role's branch, so the next attempt,
  which forks afresh, can merge or cherry-pick earlier work. Paths are read
  with `-z`, so they reach the feedback unescaped.
- **Saved work.** Every commit the daemon makes of what a role left
  uncommitted, before a merge or a new attempt, is posted to the run's
  progress in the feed (`SavedWork::describe`): the worktree, the branch,
  the commit and the files, so the operator can spot a stray `.env`. The
  commit is made by then and a retry finds nothing left to commit, so a
  notice that cannot be posted is logged as an error instead of failing
  the slot or the merge. At the merge it is posted once the outcome is
  persisted.
- **Failure.** Any other git failure fails the run as a blocker. Daemon
  commits follow `commit.gpgsign` and run without a timeout, so signing
  must not prompt. If
  persisting the outcome or acting on it fails, the merge is queued again
  and the run's driver dropped, so the sweep's retry rebuilds it from the
  store. A retry whose outcome was persisted reuses it without running git,
  since the next attempt's roles may be forking from the run worktree.

A restart between merges finds no persisted outcome, so the rebuilt driver
emits `MergeTeam` again and the merge skips what already landed. After the
outcome is persisted, the driver replays it and never merges again. Worker
worktrees are not removed when the run ends; worktree gc collects them
with the run's other worktrees (§13.2).

### 13.2 Worktree gc

One pass, `archon_daemon::gc`, collects what finished runs leave on disk.
It runs three ways:

- `archond` runs it at startup and every 30 minutes with `worktrees.auto_gc`
  on (the default), and before a dispatch the disk hold holds (§7.3).
- `archon gc [--older-than AGE] [--force]` asks the running `archond`
  (`Request::Gc`, operator-only, served in standby too) and prints what
  was removed, whose caches were deleted, the space freed, and what was
  skipped and why.
- `archon gc --offline`, or `archon gc` when no `archond` answers, collects
  without it. It takes the daemon lock (`<socket>.lock`), so it refuses
  while an `archond` runs and none starts meanwhile, and opens the store
  read-only, refusing one of another schema version. A store `archond`
  closed cleanly, with no `archon.db-wal` beside it, is opened immutable,
  so no `-wal` or `-shm` file has to be created on the full disk. `archon gc` never
  starts `archond`, which would fail on the full disk that is the usual
  reason to collect.

A pass looks at terminal items last changed before the later of its two
cutoffs, and at each workspace whose runs have all finished:

- `worktrees.cache_after` (default 1h) after its last run finished, a
  worktree's build caches go: with `worktrees.cache_dirs` set, the ignored
  files inside the listed directories; else each ignored path git lists
  (`git ls-files --others --ignored --directory`) that is or lies in a
  known build cache (`target`, `node_modules`, `__pycache__` and the like),
  none under `.archon/`. Each goes by `git clean -dX` on its literal path,
  never a nested repository: a `:(glob)**/name` pathspec would have git
  delete every wholly ignored directory, `.archon/reports/` included. A
  cache inside another ignored directory, such as bench results, stays with
  it, and so does a cache, configured or not, that holds an `.archon`
  directory, which git would delete with it.
  Untracked source, changes, commits and other ignored files stay. A
  worktree a team run set aside runs no git, so only the `cache_dirs` in
  it that are real directories, reached through no symlink, go.
- Nothing is reclaimed from the worktree of an item that may run again: one
  that failed, or that shares its worktree with a failed restack fix or
  refresh. A retry runs there and needs its reports and build output. Only
  `gc_after` removes such a worktree, or one set aside, logged at info
  with the failed items and the path; one kept for uncommitted changes
  keeps its caches too. A pass checks again before it sweeps and leaves
  the item to a later pass if the set of failed items changed since its
  plan. A snapshot it left still goes once its caches would be due.
- `worktrees.gc_after` (default 7d, or `--older-than`) after, the worktree
  goes with `git worktree remove`, comparing symlink-resolved paths as git
  does. One with uncommitted changes is kept and reported as skipped, with
  its caches deleted, unless `--force`. A scratch workspace under
  `<data>/scratch` is deleted then too.
- A succeeded, shipped run's worktree that `archond` should have removed after
  shipping (§13) but did not, having crashed between finishing the run and
  the cleanup, goes as soon as its caches are due. Only that worktree
  does: a team run's role worktrees and what it set aside wait for
  `gc_after` like any other run's.
  Shipping is recorded when a ship-kind stage from the frozen pipeline
  completed, regardless of its stage id. A repository's ship mode alone
  never triggers early removal. Runs recorded before shipping proof was
  added use normal retention. Successful non-shipping runs, including
  report-only scratch and clean worktree runs, wait for `gc_after`, or an
  explicit `--older-than` cutoff. Published report copies (§14) are outside
  the workspace and survive every gc path, including `--force` and offline gc.
  Pages published from their original files after a copy failure (§14) remain
  subject to workspace retention.
- A snapshot a `repo-readonly` run left behind (§13; its removal failed,
  or `archond` stopped first) goes whole as soon as its caches are due,
  dirty or locked, with or without `--force`: `git worktree remove --force
  --force`, then its item directory once empty. It goes only when it is a
  real directory, not a symlink, whose real path is still
  `<item-id>/snapshot` for its own item inside `worktrees.root`, and a
  worktree git lists for the repository.
- An item's experiments directory (§13.5) goes in any pass once nothing of
  the item can run, or the store no longer knows it. A symlinked root or
  entry is reported and left alone. `archond` deletes it itself, so a pass
  finds one only after a crash.

Only paths inside `worktrees.root` that git lists as worktrees of the
item's repository, scratch and experiments directories under the data dir,
and what a team run or a fresh retry set aside are touched; the repository itself (where
`repo-readonly` stages worked before they had snapshots) never is. The
repository is the registered one. For an item whose
repository was unregistered since, it is the common git directory the
worktree's `.git` file names, so its worktrees are still removed through
git.

For a team run (§13.1) this covers everything under its `team_root`: the
run worktree `main` and every `<stage>-<role>` worktree, by the same rules,
plus each directory in `<item>/.set-aside/` and each git directory in
`<common>/archon-set-aside/` whose `gitdir` file names a worktree directly
under that root. A flat item's run worktree brings each
`<worktrees>/<repo>/.set-aside/<item-id>-<n>` a fresh retry left and each
git directory in `<common>/archon-set-aside/` whose `gitdir` file names
that worktree. Set-aside directories are deleted whole, and only when
they resolve strictly inside a real (not symlinked) `.set-aside` or
`archon-set-aside` directory. A `main` a shipped run already removed is not
reported again, and an `<item>` directory gc leaves empty (but for an
empty `.set-aside`) is removed too, so no stray directory meets a later run
of the item. A team root that is itself a symlink is never followed:
nothing under it is collected, it is reported as skipped, and a removed
root is reported by its real path.

A live run's directories are never touched. Whether a workspace may go is
decided by its path, not by the item whose run left it: an item's worktree
is also the workspace of each restack fix and refresh of it, and of every
retry of any of them (`worktree::users`). Its age is that of the latest run
any of those items had in it, and it is kept, reported as skipped with the
item that uses it, while any non-terminal item (queued, dispatching,
running or blocked) would work there or a live run works in it, inside it
or in a directory holding it. `archond`'s own removal after shipping (§13)
asks the same. Items that are not terminal, or changed after the cutoff,
are not looked at. Holding the run table,
which an item retry and a dispatch take too, `archond` checks that the
store still shows the item terminal with the `updated_at` and the number
of runs the pass planned with, and the same runs, by id, of the other
items of its worktree (a refresh queued again for one base commit replaces
the earlier in the store), leaves out what a live item uses as read then, and marks the
item and its worktree's owner as being collected
(`DaemonContext::collecting`); an item retried in between, whose new run
would reuse the worktree, is left alone, even when a clock stepped back
leaves its `updated_at` as it was. A refresh or restack fix queued after
that check waits, as the dispatcher holds every item whose own id or whose
worktree's owner is marked. It then collects the item without the
run table, so git and the filesystem hold up no live run. A retry of a
marked item still queues it, but the dispatcher leaves it queued until the
mark is gone, which pokes dispatch; a fresh retry of it, which would move
the worktree the pass is removing, is refused until then. A pass stopped
mid-sweep (the workers stopped for standby, or the held-dispatch pass out
of time) leaves that sweep to finish with its mark, which pokes dispatch
as it goes all the same; a later pass leaves a marked item to it and reports
its places as skipped. Offline, the daemon lock rules out any run. Branches,
role branches and `refs/archon/saved/*` are kept.

**Aether's delegated workspaces.** A stage agent that delegates leaves
Aether workspaces registered as git worktrees of the source repository.
When a pass removes at least one run worktree, `archond` asks Aether for a
non-dry-run `storage_gc` (the `storage` feature), so Aether deletes the
delegated workspaces it no longer needs; Archon never deletes them itself.
It then runs `git worktree prune` in the source repository of each removed
worktree. A `storage_gc` that Aether does not answer within the client's
60 s, does not support, or refuses (`SweepBusy`) is logged and named in the
gc report (`GcReport.aether_gc`), never fatal; the next pass that removes a
worktree asks again. `archon gc --offline` does not ask Aether, and still
prunes.

Only a failed removal or cache deletion, or a place gc cannot read (a
registered repository that is no longer a git repository, an unreadable
set-aside directory), makes `archon gc` exit non-zero. Each is reported
against its path while gc still collects everything else; `archond` logs
them for its own passes, which a store error stops like any worker (§16).

### 13.3 The orchestrator's mirrors

The orchestrator answers a question about code by reading the code, so it
needs every registered repository at hand, and it must not hold the
operator's checkout. `archon_daemon::mirror` keeps
`<data>/orchestrator/repos/<name>` for each registered repository: a work
tree checked out detached at the base branch (`repo.base_branch`, else the
repository's `HEAD` commit, as for a worktree), whose git directory is
`<data>/mirror-git/<name>`, outside the orchestrator's workspace. The
mirror's `.git` is a file naming that directory. Like a worktree it holds
committed work only.

**What a mirror cannot do.**

- It has no remote. The daemon fetches by path, so `git push`, `git pull`
  and `git fetch` have nowhere to go, and the repository's own remotes and
  credentials are not in its config.
- It has no branch of the repository's. The repository's branches are
  fetched to `refs/mirror/*`, a namespace no push or checkout names by
  default, and a base that is not a branch to `refs/archon/base`.
- Nothing a helper writes runs as the daemon. The git directory is made by
  `git init --bare --template=`, and before every command the daemon
  rewrites its `config` to exactly its own and removes `config.worktree`,
  `info/attributes`, `commondir`, `objects/info/alternates` and
  `info/grafts`. Each refresh rewrites the `.git` file, which the daemon's
  git never reads: it names the git directory and work tree itself.
- A push is refused anyway. Every mirror's `core.hooksPath` is
  `<data>/mirror-hooks`, outside the orchestrator's workspace, whose
  `pre-push` hook exits 1, so a helper that adds a remote still cannot push
  through it. A worktree of the mirror shares that config. `--no-verify`
  skips a hook, so this guards against a mistake and is no boundary: an
  agent runs as the operator's user, and what its tools can reach beyond
  its workspace is Aether's limit (§17). What a mirror guarantees is that
  nothing in it points at the repository or its remotes.
- No hook of the repository runs. `--template=` copies none, the
  repository's hooks are never fetched, and the daemon's own git in a
  mirror runs as §13.4 describes, without the operator's global and system
  config, and with `--git-dir` and `--work-tree` naming the mirror itself,
  so a `core.worktree` written anywhere cannot aim a checkout elsewhere.
- A symbolic link is never followed. A link where the mirrors directory, a
  mirror or its git directory belongs, or a `.git` that is a directory or
  a link, is removed and made again. A link inside a mirror is a file of
  the repository like any other.

The mirror's objects are its own, fetched from the repository, so a mirror
costs about one more copy of the repository; nothing git does in a mirror
writes to the repository.

**Read-only.** The orchestrator was told never to change a repository
itself, and a Luna orchestrator still fixed a bug in its mirror with
Codex's `apply_patch` and committed it there, queueing nothing (release
1.4.0 re-gate). No Aether setting stops that: a scope names writable paths
and no read-only one, and an attended orchestrator with network runs Codex
with `danger-full-access` and Claude Code unsandboxed. So the filesystem
holds the line (`mirror::lock`): after each refresh every file of a
mirror's work tree, the `.git` file included, has no write bit, so a native
edit, a patch or a shell redirect into a file fails with `EACCES` on either
engine. Directories keep only their owner's write bit, so the operator can
remove the data directory with `rm -rf`; a file an agent creates, deletes or
renames there is undone at the next refresh (below). The daemon gives its owner
write access back only for its own checkout and removes it again, also
when the checkout fails. The mirrors directory itself and the git
directory stay writable: Aether's isolated workspace of a mirror writes
its snapshot commit and worktree into the git directory, and that copy is
where a helper builds.

Agents run as the operator's user, so one could `chmod` a mirror back
open, and a commit through git needs no write to the work tree. Each
refresh therefore first compares the mirror with the commit it last
checked out: a moved `HEAD` (with up to four of the commits made) or a
changed tracked file, staged or not, is undone by the checkout and
reported. So is a file created, deleted or replaced: the checkout cleans
untracked files and repositories, keeping ignored build output. One `System` feed entry
names the repository and the change, and a `mirror` event with
`state: "reverted"` wakes the orchestrator to queue the change instead.
The orchestrator's every turn end asks for a pass, so a write is undone
within the turn that made it.

**Refresh.** One worker (`mirror::run`) brings every mirror up to date at
start and when the operator sends a message. It refreshes one repository's
mirror when that repository is registered or changed and when one of its
items finishes (its pull request may have moved the base). Every pass also
retries a mirror that has a problem or was never made. Requests made
during a pass share the next one, and a request never waits for the
refresh. A pass resolves the base in the repository, skips
the fetch when the mirror is already there, fetches only what it lacks
otherwise, and checks out with `--force --detach`: tracked files changed
anyway are reset, untracked ones are left. A pass also follows each end of
an orchestrator turn. A git directory is made beside
its place and renamed, so a crash leaves no half-made one, and the pass
removes whatever else lies in the mirrors directory and under
`<data>/mirror-git`, an unregistered repository's mirror included.

**A refresh that fails** leaves the mirror where it was and is never
silent: one `System` feed entry names the repository and git's error, and
a quiet `mirror` event with `state: "stale"` joins the orchestrator's next
trigger (§5.4), so it knows the code it reads may be behind. The state is
kept in kv `mirror_<repo id>`, so the problem is told once, and once more
(`current`) when a later refresh succeeds. A repository whose `[models]`
refuses the orchestrator's own model gets no mirror at all (`withheld`):
the orchestrator may not read it, and a question about it is an `ask` item
under that repository's policy.

**Helpers.** A helper's `workspace_root` may be a mirror. Aether accepts it,
since it is under the orchestrator's workspace, and an isolated child gets
a git worktree of the mirror on a new branch of the mirror
(`aether-runtime`'s `workspace.rs`), which shares the mirror's config:
still no remote, still the push guard. The watchdog allows a helper there,
holds it to that repository's model policy, and cancels one placed in the
registered repository itself or under the worktrees root (§7.4).

### 13.4 The daemon's own git

An agent can write a repository's `.git/config`, its worktree's files and
often its local `origin`; git runs programs those name. Every git command
`archond` runs therefore goes through `worktree::daemon_git::DaemonGit`:

- No `GIT_*` variable or `EMAIL` of the daemon's environment is passed on.
  `GIT_TERMINAL_PROMPT=0`, an empty askpass, `GIT_ATTR_NOSYSTEM`,
  `GIT_NO_REPLACE_OBJECTS` and `GIT_NO_LAZY_FETCH` are set.
- `-c` settings outrank every config file: `core.hooksPath=/dev/null`,
  `core.fsmonitor=false`, `core.attributesFile=/dev/null`,
  no signing or signature check (`gpg.program=/bin/false`, so no program a
  repository configured signs for the daemon), no auto gc, no submodule recursion, and
  every transport but `file` refused.
- Git 2.54 also runs hooks a config names (`hook.<name>.command` and
  `.event`), with no switch for them all. Before each command, a git with the
  command's own options and environment, which cannot yet run anything, lists
  the `hook.<name>.*` names the config defines, includes followed, and the
  command gets `hook.<name>.enabled=false` for each; a failed listing, or a
  name a `-c` option cannot carry (`=`), refuses the command. The worktree,
  `gh` and local receive-pack gits do the same (the receiver is where
  `pushInsteadOf` and `insteadOf` send the push; its words are shell-quoted).
  Local receiver paths that cannot be identified unambiguously are refused;
  Git's `.git` suffix is supported for missing or empty unsuffixed paths.
  Known limit: git offers no way to name every hook at once, so a hook
  written into the config after the listing and before the command reads it
  is not disabled; closing that needs the config frozen or the agent stopped.
  The same limit covers a receiver's `includeIf.hasconfig:remote.*.url`
  that matches only the `-c` URL a pinned push gives receive-pack: the
  listing reads the receiver's config without the sender's `-c` settings.
  Both limits, including the same probe-to-run race for `gh`, are addressed
  by the queued design item “security design: sealed git that no repository
  or included config can make run a hook” (qi_01M724MBB6RMGAK7GTGNYWA7KK).
- A command is killed with all it started after 120 s, a fetch or push
  after 180 s, and fails as unavailable.
- `Sealed` git, on a repository or worktree an agent may write, reads no
  system or global config and has no credential helper. It runs only
  commands that read refs and config as data: `rev-parse`, `for-each-ref`,
  `update-ref`, `worktree list`, `worktree remove --force`, `ls-files`.

What reads file contents (a merge, a checkout, a clean check, a push or a
fetch) runs in the repository's **shadow**: `<data>/daemon-git/<sha1 or
sha256>`, a bare git directory `archond` made with `--template=`, whose
config it rewrites before every command and from which it removes
`config.worktree`, `info/attributes`, `commondir`, `objects/info/alternates`
and `info/grafts`. It reads and writes the repository's objects through
`GIT_OBJECT_DIRECTORY`, and a worktree's files with `--work-tree` and
`GIT_INDEX_FILE`. The repository's config is never read there, so no
filter, merge driver, `core.sshCommand` or `credential.helper` it names
runs, and a `.gitattributes` naming one is inert. The shadow holds no refs:
a merge is `merge-tree --write-tree` (git 2.38 or later) and `commit-tree`,
and the branch moves with a `Sealed` `update-ref`.

Shadow git reads the operator's system and global config, which an agent
does not write: a filter such as Git LFS installed there, `url.<base>.
insteadOf`, `http.*` and `credential.helper` apply, and a push or fetch
keeps `GIT_SSH_COMMAND`, `GIT_SSH` and `GIT_SSH_VARIANT` from the daemon's
environment. Only https, ssh and local `origin` URLs are used; a local
remote's `receive-pack` and `upload-pack` run with no hook. A fetch writes
no ref and no `FETCH_HEAD` in the repository, only the objects it lacks; a
base fetched to fork from or refresh onto (§13) then moves only
`refs/remotes/origin/<base>`, with a `Sealed` `update-ref`.

Removing a worktree asks the shadow what `git worktree remove` would: a
populated submodule or the worktree's own `modules`, a tracked change
(`update-index --refresh`, `diff-files`, `diff-index --cached`), or an
untracked file not ignored by the tree's `.gitignore`, the repository's
`info/exclude` or the operator's, nor a cache: `__pycache__`, `*.pyc`,
`*.pyo`, `.pytest_cache`, `.mypy_cache`, `.ruff_cache`, `.hypothesis`,
`.tox`, `.coverage` and `node_modules` at any depth, a top-level `target`,
and `worktrees.cache_dirs`. Any of them keeps the worktree; else it
goes with `worktree remove --force`, so git's own `status`, which reads the
repository's filters, never runs. A repository-only `core.excludesFile` or
`core.autocrlf` is not read, which can only keep a worktree that was clean.

A new worktree or snapshot is added with a sealed `git worktree add
--no-checkout`, then checked out with `read-tree -m -u` through a shadow at
`<worktrees.root>/.archon/daemon-git/<format>`: the repository's hooks and
filters never run, the operator's do. Not yet through the shadow: a team's
worker worktrees, merges and status (§13.1), which run no hook but the
repository's filters.

### 13.5 Build cache and durable artifacts

**Build cache.** Cargo output of agent builds filled disks (one cold build of
a mid-size workspace takes ~38 GB, 28 GB of it test-binary debuginfo and 10 GB
incremental state), so builds are lean and scoped to the item.

- *Per-item target directory (default).* Each item builds into
  `<data>/cache/<repo>/items/<item>/cargo-target`, never `/tmp`. Retries and
  later stages of the item reuse it. When the item reaches a final state
  (succeeded, failed, cancelled; a retry queues it again and recreates the
  directory) archond deletes the directory once the run's agents, and what
  they delegated, are confirmed stopped. A durable `build_release:<item>`
  obligation retries delayed cleanup on each dispatch sweep, including after
  a restart; GC leaves it to that cleanup. Deletion runs after making unreadable subdirectories owner-accessible (test suites leave
  mode-000 directories plain `rm` cannot enter). The feed and `archon status`
  say how many bytes it freed. The gc pass (§13.2) sweeps `items/*`
  directories whose item is final or gone, reporting them as item build
  directories; a name that is no item id, and an `items` directory that is a
  symlink, are left alone.
- *Shared directory (option).* `[worktrees] shared_cache = true` (per
  repository: `[cache] shared`) builds every item of the repository into
  `<data>/cache/<repo>/cargo-target`. Cargo's build lock serialises parallel
  builds of one profile, so items can hit the stage timeout; the idle
  directory is deleted after `worktrees.shared_cache_after`.
- *Off.* `[worktrees] item_cache = false` (per repository `[cache] item =
  false`) with the shared mode off leaves agents building in their worktrees,
  whose caches the worktree gc deletes.
- *Lean profile.* Unless `[worktrees] lean_builds = false` (per repository
  `[cache] lean = false`), archond's `.cargo/config.toml` sets
  `[build] incremental = false` and `debug = "line-tables-only"` for
  `[profile.dev]` and `[profile.test]`; backtraces keep file:line. Archond
  writes it (marked as its own) in `<worktrees>/<repo>/`, above every
  worktree, and removes it when neither the lean profile nor the shared
  directory applies.

Aether cannot set an agent's environment and cargo config has no per-item
templating, so the per-item directory reaches cargo through the stage
contract (`CARGO_TARGET_DIR=...`, which beats any config once exported); an agent
that ignores it builds into its worktree, whose caches gc deletes. The shared
directory is also written into the config as `target-dir`.

*Precedence (checked with cargo 1.98).* Cargo takes each key from the nearest
config, so a repository's own `.cargo/config.toml` (nearer a worktree) wins
for any key it sets, including its own `[profile]` and `target-dir`.
A `[profile]` in config beats the same setting in `Cargo.toml`, so archond's
lean profile overrides a `debug = 2` in the repository's `Cargo.toml`;
a repository that needs full debuginfo sets `[cache] lean = false` or its own
`.cargo/config.toml`. `CARGO_TARGET_DIR` and `CARGO_PROFILE_*` environment
variables beat all config files.

*Disk floor.* The low-disk hold (§7.3, `limits.min_free_gb`, default 10 GiB)
already covers builds started by new stages: no item and no stage agent is
spawned below the floor, and the data directory (where the cache lives) is
watched. It cannot stop a build a running agent starts; the lean profile and
the end-of-item deletion keep those small.

**Cache gc.** The gc pass (§13.2) also deletes a repository's shared cache
that no run started in for `worktrees.shared_cache_after` (default 14d),
unless a run of the repository is live (it is listed as skipped). While
dispatch is held for disk space, `worktrees.pressure_after` applies to caches
as to worktrees. The pass's feed note and `archon gc` / `archon status`
report caches, item build directories and artifacts removed and the bytes
freed. Live runs' worktrees are never touched.

**Artifacts.** A stage publishes files with `publish_artifact` (a file or a
directory of regular files, from inside its workspace). They are copied to
`<data>/artifacts/<item>/` under `[artifacts] max_file_mb` and `max_item_mb`
(a publish over either is refused, naming the limit), and read with
`list_artifacts` and `read_artifact` by item id after the worktree is gone.
A dependent stage's contract names its dependencies' artifact directories.
The gc pass deletes an item's artifacts `[artifacts] keep_after` (14d) after
the item settled.

**Experiments.** Reviewers, a review stage's agents and those a delegating
stage starts, copy tracked files for each ad-hoc experiment (mutant, probe,
repro) into `mktemp -d -p <data>/experiments/<item>`, never the shared
`/tmp`. The directory has its own root, so it never lies inside a scratch
workspace (`<data>/scratch/<item>`). `archond` creates it before an agent
that can review is created, the contract names it (shell-quoted when the
path needs it), and `archond` deletes it once the item settled and nothing
of it can still run: no live or in-flight stage, no run node to retire, no
descendant stop owed (§6.3). It is created under the run table while the
spawn is claimed, and renamed aside under the table, so a retry starting
meanwhile gets a fresh one, then removed. Neither the root nor an item's
directory may be a symlink. The gc pass deletes what a crash left, by the
same test (§13.2). A contract
built without the directory, as in tests, falls back to `mktemp -d`.

### 13.6 Filesystem retention and storage accounting

`[storage] retention_days = 14` governs settled item report/Lavish snapshots
and detached daemon log age; `0` disables that age expiry. Existing tighter
worktree and cache ages stay 7d and 1h; idle shared caches and item artifacts
use 14d. Existing duration settings accept `"0s"` to disable their cleanup,
including pressure acceleration. Explicit CLI `--older-than 0s` remains an
immediate request; explicit `--force` retains its established meaning.

Online workspace GC also expires owned report snapshots, holding `report_files`
before the store exactly as publication/reopen do. Only known terminal items
and reports older than the cutoff qualify; recent or unfinished runs, open
reports, item/report gates, pending questions and stack fixes exclude them.
Only `<data>/reports/<report-id>` is deleted, never source pages. GC reports
allocated bytes freed, leaves metadata intact, and reports failures for retry.
The existing metadata prune leaves item-owned files for GC, then may prune
records once their files are gone. Its existing orphan cleanup remains 7d.
Reports are left untouched by offline GC and by disabled automatic GC.

Detached daemon tracing uses a rotating writer, with `[storage] log_max_mb = 10`
and `log_max_files = 3` archives beyond the active log. Size, age and count
limits are independent; zero disables the corresponding limit. Normal
foreground execution preserves its caller's stdout/stderr destination.

`archon status` and `queue_status` expose allocated bytes by kind, including
worktrees, scratch, experiments, build caches, artifacts, report/Lavish copies, logs, the
SQLite store plus WAL/SHM, orchestrator mirrors, mirror git objects, frozen
pipeline definitions, initiative bodies, chat history and dedicated Aether.
A one-minute cache avoids full filesystem traversal for every status poll;
GC invalidates it. Symlinks are not followed; unreadable kinds carry errors.
The existing last-GC record includes report bytes freed. The same
`retention_days` bounds the store's history (§16, store pruning), never
sooner than the 14 days the merge watcher reads or `artifacts.keep_after`. Bench output roots and external Lavish service storage are
operator-owned, outside daemon GC. Mirrors, recovery/configuration files and
other lifecycle-owned data are audited separately; age alone does not authorize
removing them.

## 14. Lavish plugin

`archon-lavish` wraps the `lavish-axi` CLI. It is optional and degrades
cleanly.

```rust
pub struct Lavish { binary: PathBuf }
impl Lavish {
    pub fn detect(cfg: &LavishConfig) -> Result<Option<Lavish>>;              // None when off or not found
    pub async fn open(&self, html: &Path) -> Result<LavishSession>;           // `lavish-axi <html>` → session URL
    pub async fn poll(&self, html: &Path, reply: Option<&str>) -> Result<LavishFeedback>; // blocks until feedback
    pub async fn end(&self, html: &Path) -> Result<()>;
}
pub enum LavishFeedback { Prompts { raw: String, prompts: Vec<String> }, Ended { raw: String, prompts: Vec<String> },
                          Disconnected { raw: String }, ArtifactFailure { raw: String } }
```

- `publish_report{title, path, item?}`: the report must be an HTML file whose
  assets sit in the same directory. The orchestrator or a report stage writes
  it under `<workspace>/.archon/reports/<name>/index.html`. With Lavish
  available, `archond` opens the durable copy, records a
  `Report{id, path, url, item}`, adds
  a `Decision` feed entry with the URL, and starts **one supervised poll task
  per open report**. Each poll is a child process owned by `archond` and is
  re-run on exit until the session ends.
- Before opening or announcing a report, `archond` copies its whole directory
  (HTML and relative assets, including nested screenshots) to
  `<data>/reports/<report-id>/`. Lavish and the plain-path fallback use this
  copy, so deleting the run workspace cannot delete the published page.
  Republishing the original file keeps its id and atomically replaces the
  directory, refreshing assets and removing assets no longer present. A
  report that passes HTML validation but cannot be copied is still published
  from its original file. A System note names the report and the copy failure;
  gate page text repeats it. Such a page is **not durable**: it disappears when
  its workspace is collected. Republishing switches it to a durable copy once
  copying succeeds. Copying refuses source paths containing `..` or symlinks,
  symlinks inside the directory, special files, and directories containing the archive.
  Each copy is limited to 64 MiB, 4096 entries and 32 nested directory levels;
  files outside that directory are never copied. Invalid HTML paths and stage
  pages outside the workspace remain visible refusals. For gated stages, System
  notes and the gate question name every refused listing and its reason, even
  when another page is shown. A publication failure
  before recording removes a first publication's snapshot or restores the
  previous copy on refresh. A legacy or fallback report with no prior copy
  keeps its record and leaves the unused new copy for orphan pruning. Once
  recorded, its snapshot is retained even if announcing fails.
  Older records without a copy continue using their original path while it
  exists; republishing them creates a copy under the same id.
- One HTML file is one report. Publishing a file again, from a gate, a
  stage's `reports[]` or `publish_report`, keeps its report id, and
  for an already copied report, `lavish-axi <html>` resumes the file's
  session rather than starting a second one. Every open reopen question about the file is closed then
  (`withdrawn: the report was shown again`), because the page is showing
  again. A reopen question names its page's path, so one an older version
  left behind, which no record refers to any more, is found and closed too.
- Feedback goes to the orchestrator as a `lavish_feedback` trigger carrying
  the operator's prompts, parsed best effort from the whole poll output, and
  that output without its top-level `dom_snapshot` field, which is replaced
  by a note of its size: the page is the report file. The session,
  prompts, artifact failures and next step all stay. As a backstop the text
  is bounded at 4 KB, cut on a character boundary with a note of what was
  left out. lavish-axi writes its `next_step` instructions after the
  prompts, so a cut takes those first; each prompt's target and
  `attachments` paths, which `prompts` lacks, are cut only if the prompts
  alone pass the bound. `archond` logs the whole output at debug level
  (`RUST_LOG=archon_daemon=debug`) before trimming it. Prompts on a page
  that an open operator gate shows decide that gate instead, as a chat
  answer would (§18.3); a prompt left empty answers nothing and is dropped.
  `Ended` closes the report.
- `Disconnected` (the browser window gone past Lavish's grace period) marks
  the report `disconnected`. Its session stays resumable. Only a report
  that an open operator gate waits on (a proposal, or a `before-pr` change
  report) asks a `Question` whether to reopen it, and at most one per
  report. `archond` itself acts on the answer (`reopen` opens and polls it
  again) rather than triggering the orchestrator. If Lavish cannot show it,
  a `System` note says so and the report stays `disconnected`.
  Informational pages, such as a `with-pr` change report or a page the
  orchestrator published, ask nothing. `archon reports` lists every report
  with its state and URL. `archon reports reopen <rpt_…>` (`ReopenReport`)
  shows one again with `lavish-axi <html> --reopen`, because the operator
  asked, so a session they ended from the browser reopens too. If the file
  is gone or Lavish fails, the request fails and the record is left
  unchanged. Without Lavish it returns the file path and changes nothing.
- A reopen question is closed with `withdrawn: no gate waits on the report
  any more` as soon as no open gate waits on its report: when the gate is
  decided, when its run finishes (right after the finish withdraws the
  gate, §18.3), and at startup, which also closes questions older versions
  asked about informational pages. The same sweep closes any reopen
  question no report asks any more (older versions orphaned one when a page
  was published again): `withdrawn: the report no longer asks it` while its
  page's gate waits on a newer question, otherwise the no-gate text. An
  answer to such an orphan is still Archon's: it closes the question,
  reopens nothing (a `System` note names `archon reports reopen` when the
  answer asked to) and never reaches the orchestrator.
- A poll's failure is its report's alone; only a store failure reaches the
  event pump. A failing `lavish-axi poll`, or feedback Archon cannot act on
  (a `System` note says why), is retried with backoff from 1 s to 30 s. A
  poll task that panics is restarted the same way. After 5 failures in a
  row the report is `stopped` and a `System` note gives its path.
- When a report's item finishes, `archond` stops its poll, runs
  `lavish-axi end <html>` and then records the report `ended`, so no poll
  process outlives its item. The report file is kept. The same check runs
  at startup for items that finished while `archond` was down, so a
  session whose `end` a stop interrupted is ended then. A report shown
  again meanwhile keeps its new state. A report that
  an open gate still waits on stays open, and so does one shown only after
  its item had finished, because it was meant for review then. An agent's
  `end` still allows a plain reopen. If Lavish cannot end the session, a
  `System` note says so and the report stays `ended`.
- Each report is one `kv.report:<id>` record, so a change rewrites only
  that record. The single `kv.reports` map of earlier versions is split on
  first use. A settled report (ended, stopped, shown only as a path, or
  disconnected with no reopen question pending) is pruned 7 days after its
  last change (§16); until then a republished file keeps its id. An ended
  or disconnected report can still be reopened, so it is kept past the 7
  days for as long as its HTML file exists. `archon reports` states this
  rule. Pruning removes the durable directory together with its record,
  never the original source. Ended and disconnected copies stay resumable
  independently of workspace retention until the item-owned copy expires under
  §13.6. Item-owned snapshots are left to filesystem GC rather than deleted by
  the metadata prune. Under the same `report_files` lock
  used for publication, pruning also removes unreferenced `<report-id>` and
  `.<report-id>-<report-id>` staging directories left by cancellation, crashes
  or incomplete cleanup. Only directories whose mtime precedes the prune
  cutoff are removed; other names and symlinks are left alone. Fallback
  records never cause their original files to be removed.
- Without Lavish, `publish_report` returns `{published:false, path}` and a
  feed `Decision` shows the file path. Nothing fails.
- Pipelines never call Lavish directly. Report stages produce files, and the
  daemon publishes the files a stage lists in `structured.reports[]`.

## 15. Benchmarks

`bench/` is the `archon-bench` crate plus task data.

```
bench/
  Cargo.toml                   # archon-bench (bin)
  src/                         # runner, arms, graders, report
  tasks/<task-id>/
    task.toml                  # id, title, prompt, timeout_minutes, pipeline, tags
    fixture/                   # initial repository contents (git init'd per trial)
    hidden/                    # hidden tests, copied into the grading copy only
    reference.patch|.answer    # the reference solution (`archon-bench verify`)
    rubric.json                # answer tasks: proximity keyword groups
    grade.sh                   # run on the grading copy; exit 0 = pass; optional JSON on stdout
  graders/                     # expect_tests.py (runner summaries), rubric.py
  results/                     # gitignored: <stamp>/results.jsonl, summary.md, report.html, trials/*/logs
  .work/                       # gitignored: scratch for the crate's own tests only
```

Arms. The model is fixed per run with `--model`, and effort with `--effort`:

| Arm | How a trial runs | Tokens/cost from | Operator-visible messages |
| --- | --- | --- | --- |
| `archon` | Fresh `ARCHON_DATA_DIR`, repo registered, operator message sent via `Say`, wait for all items terminal. | Spend ledger (all stage agents + orchestrator). | Count of default-visible feed items excluding the operator's own. |
| `aether` | `create_agent` single root agent with the task prompt in the fixture workspace, wait for its task. | `agent.usage_updated` totals. | Assistant messages of the root agent. |
| `claude` | `claude -p <prompt> --output-format json --model <m> --dangerously-skip-permissions` in the workspace. | JSON `usage` and `total_cost_usd`. | 1 (the final result). |
| `codex` | `codex exec --json --dangerously-bypass-approvals-and-sandbox -m <m> <prompt>` in the workspace. | The last `turn.completed` usage (a running total). | 1. |

Isolation. Agents must never reach hidden tests, reference solutions,
rubrics, other trials or earlier results. Trial workspaces therefore live
outside the checkout, under `--work-dir` (default
`$XDG_DATA_HOME/archon-bench/work`). A work dir inside the checkout, the task
suite, the results directory or /tmp is refused. Each run gets a
traverse-only (0711) directory `<work>/<stamp>/`. Each trial gets an
unguessably named workspace in it, holding only the fixtures: each copied,
`git init`ed, committed once and tagged `bench-base`. The archon arm keeps
its private daemon state in the workspace's `.archon/`.

Agent processes run in their own process group, which is killed when the
agent exits. They get `GIT_CEILING_DIRECTORIES` set to the workspace. They
lose every variable and `PATH` entry pointing into a protected directory,
along with `CARGO_*` except `CARGO_HOME` and `CARGO_BUILD_JOBS`. There is no
OS sandbox: an agent that searched the whole disk could still find the
checkout.

Grading. After the arm stopped, the result is copied into a second
unguessable directory and `grade.sh` runs there with `$BENCH_TASK_DIR` and
`$BENCH_GRADERS`; the copy is deleted afterwards. For `aether`, `claude` and
`codex`, the result is the workspace, including uncommitted changes. For
`archon`, it is each item's run branch merged onto `bench-base` (for
multi-repo tasks, one per fixture, passed as `$BENCH_RESULT_<FIXTURE>`).

Graders restore visible tests from the task directory, never from the
agent's repository. `graders/expect_tests.py` requires the runner's own
summary to report no failures and a minimum number of passing tests, so
early exits, skipped tests or tests switched off fail. Rubric groups need
related facts within a window of each other, and over-long answers fail.
Logs, `answer.txt` and each repository's `<repo>.result.patch` (the diff
from `bench-base`) stay under `results/<stamp>/trials/<task>/<arm>/<n>/logs/`.
Workspaces are deleted after grading unless `--keep-workspaces` is passed.

Metrics per trial: `success` (grader exit status), `score` (optional grader
JSON), `wall_secs`, `input_tokens`, `output_tokens`, `cost_usd`,
`estimated_cost_usd`, `operator_messages`, `error`. Arms are compared by the
API-equivalent total, `cost_usd + estimated_cost_usd`. Results go to
`results.jsonl`, one JSON object per trial. A failed trial with an `error`
(a provider limit, a crash, a grading failure) is an infrastructure failure:
`summary.md` leaves it out of every aggregate and lists it on its own. Over
the graded trials, `summary.md` aggregates mean ± sample stdev per arm and
task, marks metrics only some trials reported with `(n=…)`, and reports
unbiased pass@k per task averaged over tasks. Archon's
wall time excludes daemon start-up and the quiet window that detects the
end. With `--lavish`, the HTML report is published.
Trials run sequentially by default. `--parallel N` is capped by the machine.

The v1 suite has at least 6 tasks: bug fix with failing test, feature with
spec tests, multi-file refactor keeping tests green, multi-repo change (two
fixtures, API and client), a question-only task (`ask` arm grading by keyword
rubric), and a review task (seeded bug must be reported).

The SWE family (`archon-bench swe`, `bench/src/swe/`) adds no task of its
own. It runs Aether's shared `swe-v1` set through Aether's runner, which
owns the instances, the sealed holdout, the labelled image cache and the
official grading. archon-bench chooses the arms: per model, the best recent
release on its released Aether, the candidate, and the native CLI. It
prints the estimate and the noise bound, drives Aether's
`evals/release_bench.py run --set swe-v1` and reads its
`aether-release-bench-aggregate/1` file through one adapter
(`swe/runner.rs`, `swe/runner/output.rs`). It saves its own reduced
aggregate and gates the release with an exact one-sided paired test per
model and split. On the holdout it discards the runner's output and Aether's
own gate reasons, and keeps only the validated totals. See
`bench/results-swe/README.md`.

## 16. Failure modes and recovery

| Failure | Detection | Recovery |
| --- | --- | --- |
| `archond` crash or restart | Startup. | Open the store, take the locks and serve the socket, then reconcile. While it reconciles, `archond` serves `hello` and reads, `status` among them with the progress (`recovering 40/120 runs`), and refuses every change, `Shutdown` included, with a `recovering` error that says to retry, once it has waited 2 s for recovery to end (so a client that just started `archond` is not refused for a short one); nothing is dispatched until it is done. The runs are rebuilt one at a time, each under the store's lock only briefly. `dispatching` items without a run go back to `queued`. For `spawning` stage runs, re-issue `create_agent` with the stored request under the same key (Aether dedupes): a `bound` one exactly as stored, a `pending` one after binding it to the run's node, which `kv.run_node:<run>` names and `get_agent` confirms live (§4.5). A node create whose reply was lost is replayed from its stored request. For `running` stage runs, `get_task`, and feed any settled outcome to the driver. Rebuild drivers with `RunDriver::resume`. Resubscribe from cursors. Finished runs whose node was not retired are retired by the first sweep, once none of their stage agents is still live in Aether (§4.5). A shipped run's worktree whose removal the crash lost is removed by worktree gc (§13.2). |
| Run node lost (Aether wiped, or cancelled in its TUI) | `get_agent` before the run's next stage is bound. | Create a replacement under `<run>:node:<generation+1>` and parent the stage agent under it (§4.5). Aether's cancel cascade has already ended the node's live stage agents; their `agent.cancelled` events settle their stages as cancelled, which the driver treats as failed work. A stage already bound to the lost node is refused when re-issued and fails. |
| Run node cancel unanswered or failed | `cancel` returns `unavailable` or an error at retirement. | The `kv.run_node:<run>` entry stays; every dispatch sweep retires finished runs with no live stage until the cancel is answered (§4.5). |
| Stage agent still ending its turn when its run finishes | `get_agent` at retirement reports it live. | The node is left for the next sweep, up to 60 s after that stage settled; then it is cancelled regardless (§4.5). Before cancellation, only agents settled within the last 60 s are asked, newest first. After cancellation all builders and descendants must be confirmed stopped before retirement permits cache deletion. |
| Aether's `[network] default` changes mid-run | `status.network_default`, read each time a stage is bound to its node. | A stage bound afterwards states the narrower of its node's network and the new default: a tightened default is honoured at once, and a loosened one never widens the node, which Aether would refuse. A stage bound before the change is replayed exactly as stored (§4.5). |
| Archon's own `aetherd` cannot start (dedicated mode) | `aether daemon` exits non-zero, or nothing listens within 10 s. | The command fails with Aether's own stderr. `archond` is not started by that command. `archon doctor` shows the instance's state. |
| Aether unreachable at start | Connect error. | Serve the Archon socket anyway. `Status` shows `aether: disconnected`. Reconnect with backoff from 1s to 30s; while nothing listens on a local socket (it is missing, or refuses) every second instead, logged once, so an aetherd that starts is found at once. No dispatch while disconnected. An `archon` command that started or restarted Archon's own aetherd, or waited while another did, waits up to 5 s for `archond` to report the link before it runs, and says so when that runs out. |
| Aether connection drops | Reader EOF or id-0 notice. | Same backoff. On reconnect, a changed `instance_id` means Aether restarted: run reconciliation (`get_agent` and `get_task` for every live stage agent and the orchestrator). |
| Aether restart kills native processes | `agent.failed` or an interrupted task. | Stage: infra retry (§6.3). Orchestrator: the supervisor path below. |
| Orchestrator failed or cancelled | Orchestrator subscription, or `get_agent` at start. | `wake` in place. If refused, `restart` (new agent from checkpoint), store the new id, and write a `System` feed entry. The first revival of a streak runs at once; each later one waits 10s, 30s, 2m, 5m, then every 10m (`supervisor::REVIVAL_BACKOFF`). A turn that ends `ready` or `waiting` closes the streak. After 3 revivals in a row, post one `Blocker`; revival never stops for good, and `archon orchestrator restart` starts a fresh agent at once. Dispatch continues, because the queue does not depend on the orchestrator. |
| Orchestrator restarted in Aether (`aether restart`) | `agent.restarted` on the orchestrator's subscription, or `restarted_as` at start and on reconnect. | Adopt the successor if its role is `archon-orchestrator`: store its id, close the failure streak, move the subscription to it, and write a `System` feed entry. Its held news follows (§5.4). A successor with another role is not adopted. A chain of restarts is followed to its newest orchestrator, and every agent left behind on the way is retired (next row). |
| Orchestrator turn hung (a model request or tool call that never answers; mail queues unread behind it) | `supervisor::watch_stalls`, every 30 s. It keeps nothing in memory: each check reads the orchestrator's turn from Aether's events (`archon_aether::turn::read`, paging back until it has the turn's start and the newest `inbox.consumed`) and the last nudge and last interrupt from `kv.orchestrator_stall_marks`, and applies one rule, `supervisor::due`. So an `archond` that restarts mid-silence carries on where it was. Progress is any tool, message, usage, inbox-read or turn event of the orchestrator itself, tool events Archon's own stream lacks included; delivered mail and a child's events are not progress. Operator mail is an unread inbox item whose sender is the operator (chat, or a GitHub request with operator standing); Archon's own notes are sent as `archon` triggers, so they are never mail, and an operator message is mail whatever its text. A silence is due when operator mail has been unread for 3 minutes, the turn has made no progress for 3 minutes, and every open tool call (calls may run in parallel) is past its bound, counted from when it was requested: a foreground call's declared timeout, capped at the 10-minute foreground cap, plus 1 minute, and 4 minutes for a call that declares none. Without mail it is due after 30 minutes of no progress. A turn whose start lies beyond the 10,000 newest events read, as when children's events fill the pages, is not judged: a call may be open that was not seen. | Nudge the turn and store the time; a stall without mail also posts a `Blocker`. If the turn makes no progress in the 2 minutes after the nudge, read it once more, and leave it alone if it moved: no note, and no interrupt counted. Otherwise send it a note naming every open call, none left out, then `interrupt` it, as Esc would, so Aether delivers the note and the queued inbox in a fresh turn, and tell the operator; an `interrupt` that fails or finds no turn is a `Blocker` naming `archon orchestrator restart`, and is tried again 5 minutes later. A nudge counts only for the silence it was sent in, so every interrupt follows a nudge of its own. An orchestrator is interrupted at most once in 5 minutes, by the stored time, with no cap on how often. |
| `archon` MCP server died in Aether (after a redeploy, say) | `mcp_servers` reports it `failed`: at every connect to Aether and every 60 s (`supervisor::MCP_CHECK_INTERVAL`). | `refresh` it, then restart the orchestrator so it gets the tools back. Both back off like revivals, and 3 failures in a row post one `Blocker` (below). |
| Orchestrator replaced while its delegated children run | Any path above that puts a new agent in charge. | The children end. Aether's `cancel` takes an agent's live descendants along; a failure does not, and neither does Aether's `restart`. So every agent that stops being the orchestrator is written to `kv.orchestrator_retired`, with the sweep it is owed, before its successor is stored, and Archon sends `cancel` for it, which Aether applies to the subtree of an agent already stopped. An adoption retires every agent between the stored orchestrator and the adopted one, each with children of its own; a manual restart and a relink follow the same chain first, so they act on the agent in charge rather than on one Aether already replaced. A background task makes the owed sweeps from `archond`'s start on: at once when one becomes owed or Aether reconnects, then with the revival backoff while it fails. A sweep is done only when Aether answers its `cancel`, no longer knows the agent, or reports it ended. Its first failure and its later success are each a `System` entry. A sweep holds no lifecycle lock, so it never delays the orchestrator in charge, which is never swept. A record that cannot be read is reset with a `Blocker` that quotes it, rather than stopping the orchestrator. Records stay through the 7-day event retention, so a retired agent's late events and its children's spend are still Archon's, and are then pruned unless a sweep is still owed. The new agent does not know what was delegated. A `wake` in place keeps the children. |
| archond's delivery of a run fails | `git push` or `gh` exits non-zero or times out, or a check of the run worktree does not hold (§8.7). | A check that does not hold, a remote branch with other commits, several open pull requests, or a PR creation rejected for an invalid base, missing head, or no commits fail the item as `stage ship: <what to change>`; missing access, a missing `origin` or a branch rule as `stage ship: BLOCKED: …`, which is a `Blocker`. Anything else is tried again by the sweep after 15 s, doubling, five times in all, then fails the item with the last error. A retry of the item delivers the same branch: nothing is forced, and the open pull request is reused. |
| `archond` stops while it delivers a run | Startup: the run is `running` at its last stage and every stage passed. | The resumed driver asks for the delivery again and the sweep makes it. With `kv.ship:<run>` written, the outcome is replayed and nothing is delivered; without it the checks, the push and the pull request lookup run again, which push nothing `origin` has and find the pull request GitHub lists, so no second one is opened. |
| A delegating stage agent settles while its children run | The stage's settle: its stored request has `leaf: false`. | `kv.descendant_stop:<stage run>` is written with the settle. No agent of that run is created (next stage or replacement), and archond does not deliver the run (§8.7), until Archon has cancelled the settled agent and Aether holds no agent beneath it in a non-terminal state; the agent is first left to end its own turn, up to 60 s. The cancel is sent once; the check is repeated each dispatcher pass and after a restart. Agents still running 120 s after the cancel are named in one `Blocker` and the run keeps waiting; a refused cancel fails the run with a `Blocker` (§6.3). |
| Aether names no caller on Archon's tools | An unnamed call that changes Archon reaches `archond`. | One `Blocker` with the fix; such calls are accepted only from an orchestrator that cannot delegate, and new generations start without `delegate`, until the orchestrator makes a named call of any kind (§11). In dedicated mode the registration is repaired and Archon's `aetherd` restarted by the next command (§4.7). |
| Orchestrator missing (first start) | No `kv.orchestrator_agent`. | Create it (§4.4). |
| `archon mcp` cannot reach `archond` | Connect error in the proxy. | A read-only tool call returns a tool error saying archond is not running, and never starts it. For any other call, `connect_or_start` autostarts `archond`, except where the path overrides mix moved and default locations (§9), when it returns that as the error (`archon daemon run --detach`, which waits until the daemon listens and fails as soon as it exits). If that fails, return a tool error with the launcher's stderr and the startup log since the last start mark (detached daemon tracing uses the size/count/age rotation in §13.6). |
| Stage exceeds deadline | Timer. | `cancel` the agent, mark the stage `timed_out`, and let the driver treat it as a failed verdict or failed work. |
| A steer is stored but Aether does not take what the live agents are owed | `update_agent`, `interrupt` or `send_message` unanswered, or a crash after the store. | The steps stay in `kv.steer_owed:<stage run>` and every sweep repeats them in order, each message under its own key so it is delivered once. A step Aether refuses is dropped with a progress note; what the steer stored reaches the stage's next agents (§6.6). |
| `archond` restarts on a steered run | Startup reconcile. | `frozen::thaw` applies the run's `run_edits` to its frozen pipeline and the driver takes its recorded aborts before `RunDriver::resume`, so the run has the stages and decisions the steers left (§6.6). |
| A kept agent cannot take its fix attempt | `get_agent` reports it not live, or Aether refuses the deadline or the message. | The agent is cancelled and a fresh one takes the attempt with the findings and the digest of the last attempt (§6.7). An unanswered call is repeated under the same key instead. |
| A resumed attempt's agent dies or ends its turn saying nothing | `resumed_outcome` at the agent's turn end and at every sweep. | Infra retry (§6.3): the kept agent is stopped and a fresh agent takes the slot. |
| A resumed attempt's final message leaves out the ship record it owes | `ShipRecord::read` of its `structured` as it settles. | The agent is asked once for the record alone (§6.7); a second miss fails the stage, saying what is wrong with the record. |
| Worktree creation fails | git exit status. | Item `failed` with git's stderr. The feed gets a `Blocker`. |
| Disk low or full | Free space below `limits.min_free_gb` at a dispatch pass, or a stage or `create_agent` failed with `database or disk is full`, `No space left on device` or `ENOSPC`. | The disk hold (§7.3): no dispatch, and one `Blocker` with the free space, the path and `archon gc`. With `worktrees.auto_gc` on, a worktree gc pass (§13.2) runs before the held dispatch. When `archond` cannot start, `archon gc --offline` collects without it. A stage that failed on a full disk is retried once space is back, without using an infra retry (§6.3); a `create_agent` that keeps failing so fails its run after 5 tries. |
| Archon's store on a full disk | SQLite `SQLITE_FULL`, mapped to `ArchonError::DiskFull` (`store: disk full: ...`). | Standby: the pump, dispatcher, trigger delivery, pruning and `archond`'s own gc passes stop, since memory may no longer match a store whose write failed. The socket keeps serving reads (`status`, items, repos, pipelines, questions, the feed, reports, the spend report), so `archon status` and `archon gc` work, and refuses everything else with the `DiskFull` error. Staying up also keeps clients that autostart `archond` from restarting it in a loop. Once free space ends the disk hold, `archond` exits cleanly, and the next command that starts it does, which recovers as after a crash. A store that fails to open on a full disk ends the start with the same error. |
| Budget exhausted | Ledger update. | Daily/total budgets stop dispatching while running agents finish. An exhausted item budget fails its run and cancels its live agents. Post a `Blocker` and a trigger. Aether's own `cost_budget` also stops the agents that carried one. |
| Model policy violated | §7.4. | Refuse the request, or cancel the agent. `Blocker`. |
| Pipeline file broken | Catalog load. | Excluded and reported. Queued items naming it fail at dispatch with the parse error. |
| Lavish missing or crashes | `detect` or poll exit. | Degrade (§14). A poll that exits abnormally is restarted with backoff, at most 5 times, and then a `System` note is posted. |
| A report poll fails or panics | Poll error, feedback Archon cannot act on, or the poll task ends abnormally. | Contained to that report (§14): a `System` note, a retry with backoff, and after 5 failures in a row the report is `stopped`. Only a store failure stops the event pump. |
| Restart during a team merge | Startup: a passed team stage without `kv.team_merge:<run>:<stage>:<attempt>`. | The rebuilt driver emits `MergeTeam` again. The merge aborts a half-done `git merge` and skips branches already on the run branch, so nothing lands twice (§13.1). |
| Restart while a run waits at an operator gate | Startup. | The gate row and any decision are persisted, and the rebuilt driver reads them. An open gate is not asked again; one whose answer was recorded without its decision is asked again (§18.3). |
| SQLite busy | rusqlite error. | WAL mode, `busy_timeout = 5s`. Only `archond` writes, and CLI reads also go through `archond`. Read tools run on four read-only connections of their own, so they never wait on the writer or its synced commits; each holds one read transaction while it is borrowed, so the reads of one reply see one commit, as under the writer's lock. The dispatcher reads on the writer. Their waiting reasons wait at most 100 ms for the run table, which an admission pass holds across its writes, and past that leave out pending spawns. `get_item` of a settled item resolves its notifications only when the writer is free, and otherwise leaves that to a later view. The WAL is checkpointed (`PASSIVE`) every 2 s on its own connection, off the writer's lock; the writer's own autocheckpoint is a backstop at 20000 pages. |
| Store growth | The pruning pass, at startup and every 10 minutes. | `kv` entries nothing reads any more, and settled history past `storage.retention_days`, are deleted (below). Only a store failure stops the pass; anything else is logged and retried next pass. |

**The `archon` MCP server.** Aether runs `archon mcp` as the `archon`
server, and it does not reconnect one whose process died: after an
`archond` redeploy the orchestrator's first tool call can fail with a broken
pipe, and every later one with an unknown tool. A running agent also keeps
the tool list it started with, so restarting the orchestrator alone does not
help, and neither does a refresh alone. The supervisor
(`supervisor::watch_mcp`) therefore asks Aether for the server's health each
time the pump connects and every 60 s:

- `ready` or `unknown` (not contacted yet): nothing to do, unless a check
  saw the server fail since the orchestrator last started; then a `ready`
  server restarts the orchestrator, whoever refreshed it.
- `failed`: send `mcp_servers {refresh:true}`. When the server comes back
  `ready`, cancel the orchestrator and `restart` it from its checkpoint (a
  fresh generation if Aether refuses), as for a revival. Nothing is
  restarted after a failed refresh, or while the server is not `ready`.
- A new orchestrator agent (a new generation, an adopted successor, a
  revival that replaced it rather than woke it in place, `archon
  orchestrator restart`) gets the server's current tools, so it ends a
  streak of failed restarts, and it clears an owed restart unless a check
  saw the server `failed` and none has seen it `ready` since. An agent
  started on a down server lacks the tools too, so it is restarted once a
  check sees the server `ready`, even when the operator refreshed it by
  hand. A successful refresh always owes a restart, since the agent running
  then may have started while the server was down. If the orchestrator is
  gone by the time a restart is due, nothing is restarted, and after a
  failure `Blocker` a `System` note says the next one starts with the tools.
- Refreshes and these restarts are each paced like revivals
  (`supervisor::REVIVAL_BACKOFF`): the first of a streak runs at once, and
  later ones wait 10 s, 30 s, 2 m, 5 m, then every 10 m, checked at the next
  60 s tick after that. A refresh streak closes once the server has been
  `ready` for 10 minutes since its last refresh; a restart streak closes
  when a restart works. After 3 failures in a row of either kind
  (`supervisor::HEALS_BEFORE_BLOCKER`), one `Blocker` says what failed and
  how to heal it by hand: `archon aether mcp refresh archon`, then
  `archon orchestrator restart`. A `System` note says when the server is
  ready again, or the orchestrator has the tools again.
- Each refresh and restart, and its outcome, writes a `System` feed entry
  and a log line, so `archon log` shows them. `archon status` shows `mcp:
  ok (38 tools)` or `mcp: FAIL <reason>`, the failed refreshes and restarts
  in a row, and the last heal (`mcp` in `--json`, with `failed_refreshes`
  and `failed_relinks`). `archon doctor` keeps its own `mcp health` check.

This state lives in memory: after an `archond` restart, the first check reads
the server's state afresh. The `archon mcp` process itself does not need
`archond` to be up when Aether starts it: it opens the socket on its first
tool call (autostarting `archond` if needed) and reopens it after a drop,
so an `archond` restart costs at most the calls in flight.

**Store pruning.** `archond` runs a pruning pass at startup and every 10
minutes (`archon_daemon::prune`). It deletes the `kv` entries below, then
settled history (after the table). Each `kv` kind is found by a primary-key
range over its prefix, so a pass costs what is still stored.

| Entry | Deleted when |
| --- | --- |
| `spawn_request:<stage run>` | Its stage run is terminal (or was never recorded); a kept agent's (§6.7) once its run's node retired as well. |
| `run_vars:<run>` | Its run is terminal (or was never inserted); only a live run's driver is rebuilt from it. |
| `team_merge:<run>:<stage>:<attempt>` | Its run is terminal (or was never inserted); like `run_vars`, only a live run's driver replays it. |
| `ship:<run>` | Its run is terminal (or was never inserted); only a live run's driver replays the delivery outcome (§8.7). |
| `run_node_agent:<agent>` | Its run finished more than 7 days ago and its node was retired (`run_node:<run>` is gone). A later event of that node at most waits the 5 s spawn grace (§4.6). |
| `link_child_<agent>`, `link_unchecked_<agent>`, `link_cancelled_<agent>` | The child's item is terminal and last changed more than 7 days ago. For the orchestrator's children, which have no item, the pass asks `get_agent` (at most 32 a pass). The first pass that finds the child ended records when, in `link_ended_<agent>`, and all its entries go 7 days after that. |
| `link_stage_agent_<agent>` | Its item is terminal and last changed more than 7 days ago (or is gone). A recorded stage agent is also found through its stage run (§4.6). |
| `inbox_unread_<agent>` | Its item is terminal (or is gone): no stage of it runs, so nothing warns from it. |
| `report:<id>` | The report is settled and last changed more than 7 days ago (§14). An ended or disconnected report is kept while its HTML file exists. |
| An entry of `orchestrator_retired` | The orchestrator was replaced more than 7 days ago and the sweep of what it left running is no longer owed (§16). |
| `descendant_stop:<stage run>` | Not by this pass: the dispatcher deletes it once Aether has confirmed the stop (§6.3). |
| `archive:<stage run>` | Not by this pass: the archive worker deletes it once Aether archived the stage agent's tree and its run's node retired. |
| `steer_owed:<stage run>` | Not by this pass: the sweep deletes each step once Aether took it, and the rest when the stage run settled (§6.6). |
| `prose_turn:<stage run>` | Not by this pass: the stall scan deletes it once its stage run settled. It holds the event sequence of the one reminder sent to a lead parked with its task open (§6.7). |
| `orchestrator_gave_up`, `orchestrator_failures` | At once: the give-up rule that wrote them was replaced by the revival backoff, and nothing reads them. |

The retention keeps what late events still need: a watched child's entry
attributes its spend and questions and lets its own children be checked,
and a pending `link_unchecked_` marker makes a replayed `agent.created`
check the child again. Entries that live state needs are never pruned:
`run_node:<run>` (deleted when the node is retired, §4.5), the held news in
`trigger_outbox` and its key counter `trigger_seq` (§5.4), the revival
streak in `orchestrator_backoff`, a replaced orchestrator whose sweep is
still owed in `orchestrator_retired`, an owed `descendant_stop:`, and the
other single keys (cursors, the orchestrator's id and
generation, the hard pause, the budget and disk holds), which do not grow
with work. An item's steer history and steered stage list
(`steers:<item>`, `shape:<item>`, §6.6) are the item's own data and stay
with it: at most 100 records and one stage list per steered item.
Questions are rows, not `kv`, so an answer not yet
delivered is never pruned, nor is a report whose reopen question waits.

**History retention.** With `storage.retention_days` above 0 (default 14),
the pass then deletes what is older than the retention, or than the 14 days
the merge watcher reads pull requests for, or than `artifacts.keep_after`,
whichever is longest: feed rows the feed never shows, and settled items with
their runs, stage runs, gates, run edits, pull request links, merge
requests, stacks, dependencies, spend and the per-item `kv` families
(`steers:`, `shape:`, `restack_fix:`, `restack_target:`,
`learning/applied/<run>`, `run_review:<run>`, a `verdict_restatement:<run>:…`
a crash left behind (§8.6), a `pr_settled:` no kept
run shares, `authority_confirmation:` of a closed question). Outcomes and lesson uses
stay for learning (store schema 18 dropped their keys to runs and items; a
reshaped run's outcome keeps a `learning/reshaped/<run>` mark). An item
stays while anything still names it: a live run or stage run, a run node not
retired yet, a steer, agent stop or archive still owed to a stage run, a build directory
release still owed, an open gate, an open
question, an open merge request, an operator correction, a live initiative,
a report record, a distillation whose lessons are not applied, a dependency,
stack, supersession link or restack fix of a kept item (a fix and its owner go together), or what gc finds through the item still on disk:
a run workspace, a flat copy a fresh retry set aside beside it, or the
item's published artifacts. So does an item with spend
on or after the cutoff's local day, so the daily and window budgets count
the same; the total budget adds the pruned sum kept in `spend_pruned`. A
pass deletes at most 25 batches of 200 items, each in one transaction
under the store lock; a batch takes items newest first, each together with
every item naming it, so a dependency chain longer than a batch goes over
later passes and a cycle of items naming each other goes whole.

**Store size and modes.** A pass that deleted anything runs
`PRAGMA incremental_vacuum` when the store allows it: a store created by
this version is `auto_vacuum = INCREMENTAL`, while an older one keeps its
free pages for reuse. `journal_size_limit` is 4 MiB on every connection,
so a WAL a checkpoint reset is cut back to that at the next commit, and
`archond` truncates the WAL (`wal_checkpoint(TRUNCATE)`) when it opens the
store and after a pass that deleted something. The data directory is
`0700` and `archon.db`, `-wal` and `-shm` are `0600`; opening a store
removes any wider bits from an existing one.

## 17. Aether limitations and how Archon handles them

1. **MCP servers are daemon-global.** There is no per-agent MCP server.
   Aether can supply caller identity when a server opts into
   `send_caller_meta`; Archon requires it for stage messaging (§5.5).
   `ToolExposure::Except` hides orchestrator mutations from stage agents;
   the other exposed calls are still treated as the orchestrator's, and
   `archond` lets a mutating one through only for the current orchestrator,
   by the caller Aether names (§11).
   In the default dedicated mode, the only daemon that loads `archon mcp` is
   Archon's own (§4.7), so the operator's plain Aether agents never see
   `mcp__archon__*`. Only in shared mode can any other Aether agent that the
   operator runs see them; it can read, and change Archon only through a
   registration that sends no caller identity, while the orchestrator in
   charge cannot delegate (§11).
2. **MCP servers load at Aether start.** Aether reads `[[mcp.servers]]` only
   when `aetherd` starts, and no command reloads them. In dedicated mode,
   `archon setup` writes the instance's config before its daemon first
   starts, so no restart is needed. When Archon changes the instance's
   registration later (a repair after an upgrade, or `archon setup
   --resync` replacing the entry), it restarts the instance's `aetherd`
   itself (§4.7). In shared mode, the
   operator must restart their own `aetherd` after the first `archon setup`,
   and `archon doctor` reports "aetherd has not loaded the archon server"
   until then. `archond` calls `mcp_servers{refresh:true}` to reconnect a
   crashed `archon mcp`, but this cannot add a server Aether never loaded.
   `aetherd` spawns `archon mcp`, which inherits `aetherd`'s environment.
   That is why the dedicated instance is always started with
   `ARCHON_SOCKET` and the Archon directories set, and why in shared mode
   `ARCHON_SOCKET` must be set wherever `aetherd` starts.
3. **No isolated-worktree option on `create_agent`.** Archon manages its own
   worktrees. They start from the committed base and do not snapshot the
   operator's working tree.
4. **Native tools are not confined to `workspace_root`.** A worktree prevents
   accidental collisions. It is not a sandbox, and read-only stages are
   read-only by instruction only. They work in a disposable snapshot
   (§13), so a build or test they run writes there rather than into the
   operator's checkout, and cannot see or disturb its uncommitted work,
   but nothing stops an agent from writing outside its workspace.
   An agent the orchestrator delegates to is given a mirror (§13.3) or the
   scratch directory, never a repository: one whose scope leads into a
   registered repository or the worktrees root is cancelled (§4.4). That
   check reads the scope Aether holds for the agent; it cannot see a path a
   native tool opens outside that scope, so a helper stays out of
   repositories by its placement and its instructions, not by a sandbox.
   The orchestrator's mirrors are the exception Archon can hold: their
   work trees are read-only on disk, and a write made anyway is undone
   and reported (§13.3).
   The same holds for a stage agent's delegated children: an editing child
   gets an isolated worktree of its own, a reading child shares the lead's
   worktree and is read-only by instruction only. For a pipeline's declared
   review (§8.2) Archon checks that a child of the lead completed on the
   reviewer's model, which Aether records. What that child read and what
   it found are not in that record: they remain the lead's report.
5. **`delegate` takes no tool exposure or approval policy for the child,
   and copies none of its parent's instructions.** A child inherits its
   parent's `config`, so the orchestrator's children see what it sees, but
   its instructions are replaced by the ones `delegate` was passed, or by
   none. A rule therefore reaches a child only when its parent writes it
   there: the orchestrator's prompt (§4.4), the stage contract (§8.6) and
   the `adaptive` build prompt each require that, by instruction only.
   Hiding `integrate_workspace` relies on
   `ToolExposure` covering harness tools on the native MCP bridge (Aether
   documents that it does), Archon's mutating tools are refused to children
   by `archond` (§11), and the §7.4 watchdog is the backstop for models.
   Under the operator's `[approval] default`, a child's gated call waits for
   an approval in Aether like the orchestrator's own (item 9). A child also
   inherits the orchestrator's memory scope, not its repository's.
6. **Costs are reported or estimated, not billed**, and unknown cost is not
   zero. Budgets are best-effort floors, and Aether's `cost_budget` does not
   stop a turn already running.
7. **`wait_for` with native background jobs is not restart-durable.** Archon
   never depends on an agent staying attached. All progress is driven by
   persisted tasks and events.
8. **An explicit `scope` denies network by default.** `[network] default`
   applies only to roots created without a scope. Archon always passes a
   scope, so it copies `status.network_default` into it (§4.4): the
   orchestrator at each creation, a run node once per generation, and stage
   agents the narrower of their node's and the default when bound (§4.5). When network is denied, the `claude-code`
   engine runs each turn sandboxed, and no stage could fetch dependencies or
   reach a remote.
9. **Approvals have no Archon surface.** Stage agents gate nothing (§4.5).
   The orchestrator keeps the operator's `[approval] default` unless the
   global `[autonomy] default` has `tools = "yolo"` (§18.4). Under `"ask"`,
   its gated calls (web tools) wait for an approval in Aether, which
   `archon chat` does not show.
10. **Network-enabled `claude-code` agents load the operator's `~/.claude`
    settings and plugins.** Stage agents therefore see the operator's own MCP
    servers, for example GitHub write tools, besides the `aether` bridge.
    `ToolExposure` filters only the bridge, so the stage contract, not Aether,
    keeps stages off them. Archon's ship modes still decide what is pushed.
11. **Pausing an agent in Aether stops it at a turn boundary.** A turn that
    is already running completes, so `archon pause --hard` does not stop a
    stage mid-turn.
12. **A delegated child's workspace must lie under its parent's.** Aether
    compares the two paths as written for a shared workspace, and resolves
    links only for an isolated one. A symlink inside the parent's workspace
    therefore passes Aether's check for a shared child while leading
    anywhere on disk. Archon keeps no such link and resolves the paths
    itself: the watchdog cancels a helper of the orchestrator whose scope
    leads into a registered repository or the worktrees root (§4.4). A
    mirror is a directory of real files under the orchestrator's workspace,
    so a helper placed in one passes both checks; a change to a repository
    is an item.
13. **Aether cancels an agent's children with it, but not when its task
    completes or fails.** A stage agent that settles while a child still
    runs would leave the child working beside the next stage. Archon owes a
    `cancel` of every settled stage agent that could delegate and starts
    nothing else in that run before Aether holds no agent beneath it in a
    non-terminal state (§6.3). Aether's `cancel` is cooperative: its answer
    means the request was taken, not that an agent has stopped, so Archon
    reads the subtree back instead of trusting the answer. It relies on
    Aether applying a `cancel` of an already ended agent to its live
    descendants. Aether's cancellation is written to do so, but its protocol
    does not state it as a contract; if a later Aether refuses such a
    `cancel`, the run fails with a `Blocker` rather than going on, and if it
    takes the `cancel` without stopping them, the run waits and a `Blocker`
    names them.
    A replaced orchestrator's children are cancelled the same way (§16) but
    its successor does not wait for them to end. They hold no repository or
    worktree (item 4), `archond` refuses them every tool that changes Archon
    (§11), and their results go to the retired agent's inbox, so the worst
    overlap is a cancelled helper finishing a write in the scratch directory
    or in a mirror, which the next refresh checks out again (§13.3). Holding
    the operator's only interface on a helper that does not end would cost
    more than that.
14. **Aether's own limits apply to the orchestrator's children.**
    `[scheduler] max_concurrent_turns` is shared with stage agents, so many
    children slow stages down. `[scheduler] run_budget_usd`, if set in the
    Aether config Archon uses, is cumulative for a run and never ages out:
    the long-lived orchestrator's run eventually crosses it, and every
    `delegate` is then refused until `archon orchestrator restart` starts a
    new run. The dedicated instance's config is seeded from the operator's
    (§4.7), so the budget is set there whenever the operator set one.

## 18. Autonomy

How much Archon does on its own is set **per item** by five knobs. There are
no presets or profiles. The orchestrator picks each knob from the change's
risk and the operator's directives, within a ceiling that only the operator
can raise. The types are in `archon_core::autonomy`.

### 18.1 Knobs

| Knob | Values, least to most autonomous | Effect |
| --- | --- | --- |
| `review` | `strict`, `standard`, `none` | With no pipeline named, the item runs `direct` at that level. A pipeline that holds its own review (`adaptive`, `direct`; §8.2) runs at the level asked: two (second reviewer mandatory), one (with optional escalation to a second), or no independent reviewers, verified. One with gated review and test stages fixes the level from them, and a `review` that contradicts it is refused. |
| `proposal` | `lavish`, `off` | `lavish`: a `propose` stage first writes `.archon/reports/proposal/index.html`, and the run waits for the operator (§18.3). The approved proposal, with the operator's note, goes into every later stage's prompt. |
| `report` | `before-pr`, `with-pr`, `off` | `with-pr`: a report stage before shipping writes `.archon/reports/change/index.html`. The page is published, the report goes into the PR body, and nothing waits. `before-pr` also waits for the operator before shipping (§18.3). |
| `merge` | `manual`, `auto` | `auto` sets `{{ship.auto_merge}}`: archond asks GitHub to merge the PR once its checks allow (§8.7), and a ship stage of a pipeline that has one merges its own. Under `manual`, the operator can still have one merged on request (§18.6). |
| `tools` | `guarded`, `yolo` | What the item's agents may use (§18.4). |

The defaults are `review = standard`, `proposal = off`, `report = off`,
`merge = manual` and `tools = guarded`. `[autonomy] default` in either
config file changes them (§9). The enqueue resolves the knobs once and
stores them on the item (`QueueItem.autonomy`), and a retry keeps them.
`proposal`, `report` and `merge` mean something only for a pipeline that
ships (`[pipeline.ship]` or a ship stage). Other pipelines run with `off`,
`off` and `manual`, and they refuse anything else. `tools` applies to every pipeline.

**Inserted stages.** When a knob needs a `propose` stage or a change report
and the pipeline declares none, `archon_pipeline::autonomy::augment` inserts
one: `propose` first, `report` last, right before the change ships (before
the ship stage of a pipeline that has one). Each inserted stage has
`fan_out = 1`, no gate, a 45-minute timeout and the shared prompt from
`pipelines/_shared/`. If `model_plan` leaves it out, it gets the first
choice of the pipeline's first stage. A pipeline that declares a `propose`
stage, or a `report` stage before the change ships, gets no duplicate, and
the knobs gate the declared stage. The run's frozen snapshot holds the
augmented pipeline, so a restart replays the same stages.

### 18.2 The ceiling

`AutonomyPolicy::resolve` builds the defaults and the ceiling of one
repository in three steps:

1. The global `[autonomy] max`, laid over the built-in ceiling. The built-in
   ceiling allows everything except `merge = auto`.
2. The registry's ceiling for the repository. It replaces the global ceiling
   knob by knob, because only the operator can set it:
   `archon repo set api --autonomy-max review=none,merge=auto`.
   `archon repo add --auto-merge` sets `merge=auto`, and
   `repo set --auto-merge true|false` changes only that knob.
   `repo set --grant-merge` is no part of the ceiling (§18.6).
3. The repository's `.archon/config.toml` `[autonomy]`. Its `max` and
   `default` can only lower.

A global default above the global ceiling is a config error. Defaults above
a repository's lower ceiling are clipped to it. The daemon checks every
enqueue against the ceiling, and it checks again when a run starts in case
the operator lowered it in the meantime. A refusal names what is allowed:

```
autonomy for repo api asks for more than its ceiling allows: merge=auto (allowed: manual).
The ceiling lists the values each knob may take; choose one of them, or have the operator
raise the ceiling (`[autonomy] max` in config.toml or `archon repo set --autonomy-max`)
```

Nothing that reaches Archon over MCP can raise a ceiling. `RepoUpdate` and a
`RepoAdd` with `auto_merge` are operator-only (§10), Archon writes no config
file, and directives never raise it (§18.5).

Store migration 2 carries over the old `auto_merge` flag. A repository that
had it gets the ceiling `merge=auto`. Existing items get knobs that match
their pipeline (`quick-pr` gets `review = none`, `strict-pr-review` gets
`strict`, anything else `standard`), plus `merge = auto` where their
repository had `auto_merge`. So queued and running items behave as before.

Store migration 3 keeps idempotent enqueues working across that upgrade. An
enqueue's key is matched against a fingerprint of the fields it resolved to,
and since migration 2 that fingerprint includes the knobs. Items enqueued
before migration 2 get their original fingerprint back, without knobs. Their
key then matches a retry that asks for no knob and agrees on every other
field, whatever knobs the retry resolves to; a retry that names a knob is a
different request and is refused.

### 18.3 Operator gates

A gate is the passed `propose` stage of an item with `proposal = lavish`, or
the passed change-report stage of an item with `report = before-pr`.

1. The `RunDriver` returns `AwaitOperator`. The run moves to
   `awaiting_operator{stage_id, attempt, subject}`, and no agent runs for it.
2. `archond` records an `OperatorGate` row keyed `(run, stage_id, attempt)`,
   so a replayed wait finds the same gate. It publishes the stage's page with
   Lavish, or names the file path without it, and asks a `Question`:

   ```
   Approve the direction for qi_… "Add a greeting flag"? Answer yes (a note after it
   goes along), reject to cancel the item, or give feedback and the proposal is redone
   with it.
   Page: http://127.0.0.1:4455/session/…
   <the stage's summary>
   ```

   The options are `yes` and `reject`. In chat the operator types
   `/answer 3 yes`, `/answer 3 <feedback>` or `/answer 3 reject`; `archon answer 3 …`
   works the same, because `3` is the question's permanent number (§5.2).
   If the gate was decided elsewhere in the meantime (step 4), `archon
   answer 3` is refused and never decides a different gate. It prints the
   number, id and first line of the question it answered. With the question,
   `archond` pushes a `gate_opened` event (§5.4), from which the orchestrator
   restates the gate in its Aether chat, where the operator can answer with
   a message that is exactly `/answer 3 …` (§5.2, dedicated mode).
3. `GateDecision::from_answer` reads the answer. `yes`, `y`, `approve`,
   `ok` or `lgtm` approves, and any text after the word is a note.
   `reject`, `cancel` or a bare `no` rejects, and text after `reject` is the
   reason. Anything else asks for a revision, with the whole answer as the
   feedback.
4. **Lavish.** Prompts typed on the gate's page decide it the same way and
   close its chat question once the decision is acted on. Whichever answer
   comes first wins. Neither answer reaches the orchestrator. Either way, a
   decision that fails leaves the question open to answer again (§5.2).
5. **Approve** starts the next stage. **Revise** re-runs the `propose` stage
   with the feedback, or for a change report the pipeline's first work
   stage, and every stage after it runs again. The feedback reaches that
   stage even if its prompt has no `{{feedback}}` (§6.4). A revision is a
   fresh round of work: each stage it re-runs gets its full `on_fail`
   fix-loop budget again. After 5 revisions of one gate the run fails, which
   bounds the total. **Reject** cancels the item with the reason, and the
   orchestrator hears of it as `item_finished`.

The gate and its decision are persisted before the run moves on. After a
restart the driver is rebuilt with the recorded decisions. An open gate is
not asked twice. A gate whose answer was recorded but whose decision was
not is asked again. When a run finishes or is cancelled, its open gates are
withdrawn and their questions closed, with their feed answers, in the same
transaction. At startup, `archond` also closes any question an older version
left open on a withdrawn gate. A "Reopen it?" question about a gate's page
closes with the gate, right after the decision or the finish (§14).

A retry keeps an approved proposal. A new run of the item starts past its
proposal gate when the item's latest run approved its last proposal gate
(or started past one itself), works on the same branch, and started with
the brief the item has now; `archond` keeps a fingerprint of a gated run's
brief for that. The later stages get the approved summary and note as
before, and a restart rebuilds the driver past the same proposal. A fresh
retry (its new branch lacks the proposal page), a brief the operator
amended, and a proposal that was revised, rejected, left undecided or never
gated all propose again. An automatic repair (`auto_repair`) amends the brief with
the refusal it repairs. For live design items it carries the run's brief
fingerprint across that amendment only when the fingerprint still matched the brief before it: the
repaired run starts past an approved proposal (an approved live design is
not designed again), while an amendment the operator made in between still
proposes again.

### 18.4 Tool exposure

| Agent | `tools = guarded` | `tools = yolo` |
| --- | --- | --- |
| Orchestrator | The operator's `[approval] default`. Hides `integrate_workspace`, and `delegate` while Aether names no callers (§11). | `approval: {"require_for": []}`. Hides the same tools. |
| Its delegated children | Inherit its approval policy and tool exposure. `archond` refuses them Archon's mutating tools (§11). | The same, so nothing waits. |
| Stage agents | Approval gates nothing (they are headless, §4.5). A leaf, unless the stage sets `allow_delegation` (`leaf = false`). Exposes the stage tools (`message_orchestrator`, the artifact tools, `submit_verdict`, `request_status`), hides the other Archon tools and Aether's schedule tools. | Approval gates nothing. May delegate (`leaf = false`). Exposes the same stage tools and Archon's read-only tools; hides Aether's schedule tools. |
| Their subagents | Inherit their parent's approval policy and tool exposure. | The same, so nothing waits. |

A stage agent's `tools` knob is the item's. The orchestrator serves every
item, so its knob is the global `[autonomy] default` `tools`. A change
applies from the orchestrator's next generation, and
`archon orchestrator restart` applies it at once.

What stays hidden, and why:

- **`integrate_workspace`, from the orchestrator.** It copies a delegated
  child's edits into the parent's workspace. A change to a repository must
  be an item, so that the worktree, the pipeline's gates, the ship mode, the
  caps and the autonomy ceiling apply; a child's edits would bypass all of
  them.
  `delegate` itself is exposed: the orchestrator uses it for work that
  changes no repository (§4.4). Of the limits an item has, the model policy
  and the daily and total budgets reach such a child; the caps and the
  autonomy knobs do not.
- **Archon's mutating tools, from stage agents.** `enqueue`, `cancel_item`,
  `pause`, `notify`, `set_directive` and the rest act for the orchestrator.
  A stage could otherwise queue work, cancel its own item or change
  directives outside the orchestrator's decisions and the operator's chat.
  The orchestrator's children are not hidden from them, because `delegate`
  cannot narrow tools; `archond` refuses their calls instead (§11).
  Under `yolo`, the read-only tools (`get_item`, `list_queue`,
  `list_pipelines`, …) are exposed. `message_orchestrator` is the mutation
  exception in every mode: it records attributed news without changing
  queue decisions (§5.5).
- **Aether's `delegate`, from `guarded` stage agents whose stage does not
  set `allow_delegation`.** They are created as leaves. A stage that sets
  `allow_delegation = true` gets `leaf = false` under `guarded` too, and
  `tools = yolo` lets every stage agent delegate. The flag changes nothing
  else: which Archon tools the agent sees still follows the item's `tools`.
  Aether's isolated delegated workspaces are managed Git worktrees that
  share the repository's Git objects. They materialise the tracked files
  and the untracked files that are not ignored; ignored caches and build
  outputs are left out. What a child builds in its worktree still costs
  disk.
- **Aether's own tools, from a stage agent that can delegate.** `leaf =
  false` also brings Aether's orchestration tools, to guarded stage agents
  for the first time. The same list applies under `guarded` and `yolo`, and
  a child inherits it:
  - Hidden: `create_schedule`, `update_schedule` and `list_schedules`. A
    stage is bounded work that Archon settles and stops; a schedule would
    wake an agent after its stage ended, outside every cap and budget of
    the item.
  - Hidden where the pipeline's workspace is `repo-readonly`:
    `integrate_workspace`. Nothing is integrated into a read-only workspace,
    and its delegation rules offer no isolated children (§8.6).
  - Kept: `delegate`; `integrate_workspace` in a writable workspace, which
    is how an isolated child's accepted edits reach the lead's worktree;
    `list_agents`, `list_tasks`, `read_task` and `cancel_agent`, with which
    a lead follows, reads and stops its own children; and `list_models`,
    which shows what is connected, while the delegation rules state what is
    allowed and the watchdog enforces it (§7.4). Aether lets `cancel_agent`
    act only on the caller's own delegated descendants; the read tools are
    Aether's listings, which Archon does not narrow.

### 18.5 Operator directives

A directive is a standing instruction in plain language, such as "fully
autonomous today, auto-merge everything" or "propose first for anything in
auth/".

- The operator records one with `archon autonomy direct <text…> [--hours N]`.
  When the operator says one in chat, or in a GitHub request that Aether
  delivered with operator standing (`docs/github-watcher.md`), the
  orchestrator records it with `set_directive`. Each directive gets a `dir_…` id and may expire after 1 to
  720 hours. A directive is at most 500 characters, and at most 20 are in
  force at once.
- The first trigger of an orchestrator generation carries the directives
  in force, later ones what changed, and all of them again after a
  restart, a revival or a compacted context (§5.4). `autonomy_policy`
  lists them at any time, so they survive whatever the orchestrator's
  context loses.
- Directives steer the orchestrator's choice of knobs within the ceiling and
  never raise it. "Auto-merge everything" under a `merge = manual` ceiling
  gets the refusal, and the orchestrator tells the operator which setting to
  change.
- `archon autonomy clear <id>` or `--all`, or the `clear_directive` tool,
  ends directives early. Expired ones are pruned. Each change adds a
  `System` note to the feed.

`archon autonomy [--repo R]` shows the defaults, the ceiling and the
directives. `archon status` adds the global policy and the gates that are
waiting, and `archon queue show` shows an item's knobs and gates. The
orchestrator states the knobs it chose, with a reason, in the `decision` it
notifies for each item.


### 18.6 Merges the operator asks for

`merge = manual` keeps an item's pull request open for a person to merge.
The operator may still have archond merge one, without raising the ceiling,
by asking for it. archond merges at once only on the operator's own
command; for the orchestrator's `request_merge` it asks the operator, unless
the repository's `grant_merge` lets it take the orchestrator's word that the
operator asked (in shared mode a `[listen]` client can also be that
operator). The types are in
`archon_core::merge`, and `executor::operator_merge` is the one merge path.

**Who may ask.**

- `archon merge <item> [--ignore-checks]` on the operator's socket, or
  `/merge <item> [--ignore-checks]` in `archon chat`. Both merge at once.
  The request is operator-only, so `archon mcp` and agents are refused it.
- A whole-message `/merge <item> [--ignore-checks]` from the `user` actor in
  the orchestrator's Aether chat merges at once, in dedicated mode only
  (§5.2): in shared mode a `[listen]` client is the same actor. A refusal
  before anything began comes to the orchestrator as `chat_merge_refused`.
- The orchestrator's `request_merge {item, reason}`, for an operator's plain
  request in chat or in a GitHub request with operator standing. archond
  asks its own question, "Merge … ?" with the options `yes`,
  `yes ignore-checks` and `no`. Only the operator answers it: `/answer`
  in archon chat or Aether's chat, or `archon answer`. `record_chat_answer` is refused for
  it, and an answer that is not an option leaves it open.
- `grant_merge = true` on a repository (`archon repo set R --grant-merge
  true`) stands in for that question. It has no expiry and is independent of
  the ceiling. Under it, a `request_merge` for an item reviewed at
  `standard` or `strict` whose checks are all green merges with no question.
  When its checks are pending and none failed, the request is recorded as
  `awaiting_checks` (kept as `queued` in the store's `state` column) and no
  question is asked. The coordination pass reads the checks again and merges
  once all are green; a failed check or 60 minutes without a result asks the
  operator instead, and a moved head or closed pull request refuses it. The
  `merge_finished` news says it waited. The operator's own `merge` replaces a
  waiting request, a read of GitHub that fails is retried on the next pass, and
  turning the grant off makes the pass ask instead of merge. While GitHub still
  reports `mergeable` as `UNKNOWN` (after the base moved), a request, granted or
  confirmed by the operator, is recorded as `awaiting_mergeability` (also kept
  as `queued`) and keeps its confirmation: the `mergeability waits` worker reads
  the pull request again after 5 s, growing to 60 s, and merges once it is
  `MERGEABLE` and the other conditions hold; `CONFLICTING`, a moved head or
  60 minutes without an answer refuses it, naming the `gh pr view` to run. Red checks, no checks or `review =
  none` are still asked at once. A change to the grant posts a `System` note.
- `merge_waive_checks = ["next"]` on a repository (operator only, set by
  `/archon set --repo R merge_waive_checks=next` or a `repo_update` patch;
  empty by default, so older stores load unchanged) lists base branches whose
  reviewed pull requests merge under `grant_merge` without waiting for their
  checks, failed ones included. The merge's result says the checks were waived by that setting.
  It never applies to a pull request whose head moved after the review, as
  that is refused before. Adding a branch needs the operator's confirmation.

**What a merge needs.** Each is checked just before `gh pr merge`, and
for `request_merge` also before asking, against what `gh pr view --json
state,isDraft,headRefOid,baseRefName,mergeable,statusCheckRollup` shows:

- The item succeeded and archond delivered its pull request (§8.7).
- The pull request is open, not a draft, and `MERGEABLE`.
- Its head is the commit the run's checks and review passed, or a later
  head that review carries over to: on the item's own pull request, every
  commit after the reviewed one is a merge, on the first-parent chain, of
  a commit that GitHub's base (`baseRefOid`, fetched by id, as is the head
  from `refs/pull/<n>/head`) holds, whose tree is either `git merge-tree`'s
  clean merge of its parents or, for a squash or rebase landing of a stack
  parent merged over (§8.8), its first parent's own tree when the merged
  commit has exactly the tree of a commit in the recorded stack parent's
  ancestry outside the base, or of its own ancestor merged by an earlier
  merge in the chain, which is also checked. A tree that merely matches another
  commit is no proof. Any other commit, a resolved conflict or an added
  change keeps the refusal, naming why. The request records the reviewed commit and why as
  `carried`, its question and result say so, and the merge is pinned to the
  new head. A merge the operator confirmed stays at the head the question
  named: a later one is refused, and asked again.
- Its base is the item's base, and no stack parent is unmerged. A child
  restacked after its parent merged has a new head, so it needs a retry.
  A parent row pinned to a run counts as merged only by a merge of that
  run, or by the base holding the head the row recorded.
- Every check is green, unless the operator acknowledged them with
  `--ignore-checks` or `yes ignore-checks`.

**Another's pull request.** An item delivered `onto` an owner's pull
request is never merged: it carries commits Archon never reviewed. A
pull request Archon did not open, a fork's included, merges only through a
succeeded item of a pipeline that pushes nothing (the built-in `review`)
queued `onto` it. At enqueue such an item freezes the pull request with
`review_only` set, which alone admits a fork or a repository `gh` cannot
push to; its branch starts at the frozen head (a fork's fetched from
`refs/pull/<n>/head`). Every start of an `onto` item, review or delivery,
fetches the base branch from `origin` (§13.4, `origin/<base>` alone moves) and
records the head's merge base with it as `base_commit`; a failed fetch fails
the start. Its review covers the whole pull request from its
merge base, the fork point with the base commit GitHub shows for that
pull request (`baseRefOid`), fetched by id: no local ref, tracking ref or
remote URL moves it. A pull request retargeted since enqueue, so that
GitHub shows a base branch other than the frozen one, passes nothing, nor
does a pass whose reviewer names no base it read from.
When the review is counted
(§8.2), archond records the branch head it passed as `reviewed_head`, and
the fork its reviewers read from as `reviewed_fork`, in the stage's
structured result, keys no agent can write; a branch moved off the frozen
head is refused, and a pass with no `reviewed_fork` counts for nothing. A merge of that item then needs, besides
the above:

- a recorded `reviewed_head` equal to the frozen head, and GitHub's head
  still at it: a head that moved since is refused naming both commits;
- every check green: `--ignore-checks`, `yes ignore-checks` and
  `merge_waive_checks` do not apply, and `merge = auto` never does. The
  checks are read again after the merge method, as the last read before
  `gh pr merge`. Known limit: GitHub cannot pin check states to a merge,
  so a check that turns red in the round trip after that read is not
  seen (Archon's own merges share this window). Branch protection or a
  ruleset with required checks closes it;
- the base commit GitHub shows for the pull request, fetched by id, still
  holding `reviewed_fork`: a base force-pushed back or rewritten past
  commits of the pull request after the review would bring them in
  unread, so it is refused, naming both commits. Known limit: `gh pr
  merge` pins only the head, so a base rewritten in the round trip after
  that last read is not seen; branch protection that forbids force-pushes
  to the base closes it.

The method is chosen as for any merge, and no author is passed, so GitHub
credits the pull request's author. An item that `depends_on` such a review
item starts from its reviewed head and opens its own pull request into
that pull request's base; at ship, `gh` must show the reviewed pull request
open, or merged, at that head, which becomes the floor of the attribution
and foreign commit checks (§8.7): those commits must be ancestors of the
item's head, unchanged, and every other foreign commit is still refused. Past that
floor only commits in the base commit GitHub shows for the reviewed pull
request (`baseRefOid`), fetched by id at delivery, are exempt, and only
while it still holds `reviewed_fork`: no local or tracking ref counts, nor
a remote URL or rewrite, nor a stack parent's branch. Base commits newer
than GitHub's `baseRefOid` are refused until GitHub shows them. A
refresh of such an item, or a fix of its stack, keeps that floor, and so
does an item stacked on it, at any depth, through `depends_on`. The
restack sweep (§8.8) never merges a moved or merged parent into such an
item's branch in place, nor does a refresh merge a landed parent there:
the branch stays as delivered, the operator is told once per head, and once
no parent is open `archon queue refresh` restacks it through a refresh
item whose delivery checks that floor. Nothing is ever pushed to the
reviewed pull request's branch.

**The merge.** A `merge_requests` row (store V13) is written before any
GitHub write, and an item has at most one open. archond then runs `gh pr
merge <url> --match-head-commit <sha>` with the first method the repository
allows (`--squash`, `--merge`, `--rebase`), never `--admin` or `--auto`, and
reads the pull request back. Only `MERGED` at that head counts as merged.
If GitHub cannot be read back, the row stays `merging`. The coordination
pass settles a row left `merging` by a restart or for 10 minutes: `merged`
when GitHub shows the merge at that head, otherwise `refused` ("ask again").
It is never sent twice.

**Audit.** Each end posts an `Outcome` to the feed (a refusal posts a
`Blocker`) and `merge_finished` news to the orchestrator. That news wakes
it when it asked or the request came from its chat. `archon queue show`
prints a `merge:` line. `archon status` shows the merges waiting, and it
and `archon autonomy` show the repositories with `grant_merge`.

### 18.7 Operator authority

The user-level description is [`operator-authority.md`](operator-authority.md).
This section records the mechanism. Code: `archon-daemon/src/authority/`,
`archon_core::authority`, `operator_commands.rs`.

**Provenance.** `archon-aether::events` derives an `OperatorChannel`
(`AetherChat` or `Github {repository, number, login}`) from the inbox
envelope. Chat counts only from the `user` actor. A GitHub trigger counts
only when `kind = external_trigger`, `source = github`, the envelope's
top-level `operator` flag (Aether protocol 17) is true, and the payload
carries a valid repository, thread number and requester login. Text markers
are never read. `authority::evidence::record` stores each message once under
`operator_message:<agent>:<seq>` with its original event time (a replay keeps
the first record) and prunes after seven days.

**Entry points.** (1) Whole-message commands, parsed by
`authority::commands`, `chat_answer` and `chat_merge`, applied by
`authority::command`. (2) `request_authority {utterance, quote, reason,
action}`, MCP, current orchestrator only, via `authority::request`. A
citation must be a recorded message, at most 60 minutes old, containing the
quote; in shared mode only a GitHub one is accepted. `answer` actions are
limited to proposal and report gates and need the message to be newer than
the gate.

**Gate order** in `authority::perform`: resolve `undo` into its stored
inverse; `check_channel` (finite allowlist, no GitHub watcher change, no chat
in shared mode); snapshot the affected state; if the action loosens
(`needs_confirmation`; actions that cannot be ordered count as loosening),
refuse a GitHub source when `authority.github_may_loosen = false`, else ask a
confirmation for a cited prose request. Explicit commands apply immediately
through `apply_audited`; the GitHub switch still applies. The allowlist is repository add,
update and remove, caps, pause and resume, directives, lessons and learning
corrections, and watcher configuration. Shutdown, setup, update, destructive
GC and nested requests are outside it.

**Confirmations.** `ask` stores `authority_confirmation:<question id>`
(action, snapshot, evidence, `first_reply`, state `waiting → executing →
applied | declined`) before inserting an ordinary numbered `Question`, so
the question is answered only through `authority::decide`. `yes` is refused
if the snapshot differs from the current state, and `executing` is persisted
before effects so a crash cannot replay. A bare reply to a live confirmation (`bare_reply`) binds
to the first operator message since the question, only while exactly one
confirmation waits, from the same channel (same GitHub thread and login).
`request_authority` refuses to answer a confirmation. A `no` is taken in any
state, without checking whether the action could still apply (the sender is still
checked), and applies or undoes nothing. In the same channel, a later bare
`no` can dismiss the sole waiting confirmation once Archon can establish that
it is stale. When none waits, it reaches the only matching ended confirmation
still left open. A settled confirmation closes by itself (§5.2) and its state
then forbids applying it.

**Audit and undo.** Each step appends a typed `FeedEntry::Authority
{evidence, action, result, before, after}`: requested, awaiting operator,
applied, declined or refused. `history::record` writes, in the same
transaction as the applied entry, `authority_change:<feed seq>` holding a
concrete inverse (settings, registry or item patch built from the *before* snapshot)
and the *after* snapshot. `/archon undo N` runs the inverse only if the
current snapshot still equals that *after*, through the same gates, so
restoring a looser value asks for a cited request. Explicit `/archon undo`
applies directly. `UndoAuthority` is not a standalone socket command;
`archon chat` sends `OperatorCommand`, authenticated by the operator socket,
with `ArchonChat` evidence and no Aether agent citation.

**Storage.** Messages, confirmations and undo records use the existing
key-value table, not new tables: they are small, keyed, pruned or terminal,
and read only by key. The feed is the durable, user-visible record.

**Versions.** Archon protocol 13 adds `RequestAuthority`, `UndoAuthority` and
`Guide`. GitHub operator standing needs Aether protocol 17.

**Prompt budgets.** Core orchestrator prompt ≤ 12 KiB; each on-demand guide
topic (`guide`: `authority`, `github`) ≤ 4 KiB, enforced by a test; MCP tool
list ≤ 28 KiB; a new tool ≤ 1.5 KiB.

**Settings and items.** `operator_settings/global` and `operator_settings/repo/<id>`
store validated overlays, mirrored in memory after persistence. Config < global
layer < registry + repo layer < lowering repo file. `settings` shows sources;
`SetCaps` persists in the global layer. `SetSettings` and `ResetSettings` use
previews for confirmation and guarded inverses for undo. Item autonomy is mutable
within the ceiling; verified authority may waive only that ceiling, preserving
pipeline/state invariants and the shipped-head guard. See
[operator-authority.md](operator-authority.md) for supported fields and limits.

**Not yet:** full-auto, TUI orchestrator restart, per-repo daily/total budgets
and concurrency limits. Unsupported settings are refused.

## Design sessions

`proposal = live` ([design-sessions.md](design-sessions.md)) inserts the
`design` stage (kind `Design`, `keep`) instead of `propose` and reuses the
proposal gate and `approve_intent` unchanged.

**Ownership.** The agent owns the dev server, started in its worktree under
`setsid`, because archond never runs a command read from a worktree. archond
owns the headless Chromium (a child with a cleared environment, a fresh profile
and a debugging pipe), the CDP client, the session and note store and the frame
relay. The agent gets no browser handle; it reports with the MCP tools
`design_preview` and `design_note`, reads its chains with `design_history`
and its repository's saved preview recipe with `design_recipe`, accepted only
from the live design stage's agent. `design_preview` saves the recipe it
carries in the `kv` table once the page and the recipe's readiness checks
answer.

**Commit check and Undo.** archond accepts a note's `done` only when HEAD is
the reported commit, that commit has one parent and the parent is the note's
recorded base. Anything else marks the note failed with `history_changed` and
leaves the worktree. The check, and Undo, run through the sealed and shadow git
of §13.4, never a porcelain git in the worktree. Undo computes what `git revert
--no-edit` computes with `merge-tree --write-tree`, builds the commit with
`commit-tree` and moves the branch with `stack::advance`, a compare-and-set
from the pre-revert HEAD. A conflict writes nothing. "Undone" is derived from a
done revert note that names the note, never stored and never set by an agent.

**Crash-window reconciliation.** A revert stores its new commit on its note
before `advance`. On start, a working revert note is done if HEAD is that
commit, its only parent is the base and the tree is clean; otherwise it is
failed `history_changed` and the worktree is left. Owed deliveries are kept
under a key and resent by a sweep, as steer steps are; browsers are reaped by
pid and start time.

**Ledger from records.** At Finish archond freezes the session and builds the
approved intent from its own rows, never from the agent's `structured` output:
it starts from the item's current intent and adds one requirement `D<n>` per
active note. If the operator includes a picture, the ledger uses the final
capture or falls back to the note’s after picture (not one Finish rejected). A note's picture is stored
only after the reporting agent has read it and reported `picture_ok`, and the
requirement of a note without one says the operator's words and the commit are
the reference. The executor's
`verify` and open-gate paths use it for a `Design` gate stage, so the rest of
the gate flow is unchanged.

## 19. Learning

Learning records observations without model calls; only distillation spends through
an ordinary budgeted errand. Explicit model plans and operator instructions take
precedence over learned advice.

**Outcomes and settlement.** A terminal run commits before optional capture.
`learned::finished` logs capture failures and emits a deduplicated feed report;
learning never prevents announce, follow-up agent stops or cleanup. Agent-supplied
`diff_stat` is optional and malformed forms are ignored. Git's measured diff takes
precedence. The maintenance worker uses recurring keyset scans of at most 20 rows,
including after initial import, to recover missing outcomes. Bad records get
`learning/backfill/skipped/<run>` diagnostics and the cursor advances. Repairing a
record and removing its marker permits another attempt. Distillation runs do not
produce outcomes. Late-correction input excludes imported and pre-upgrade runs
and takes at most 100 recent observations.

Costs captured at finish are provisional. Outcome reads, routing, statistics and
pending `items_finished` delivery consult the current spend ledger, so late final
billing can raise or lower the reported amount. Delegated agents are included and
reused leads are charged once. `cost_provisional` reports whether observed charges
have settled. Model steers append idempotent `StageRun.model_segments` in the JSON
data column, keeping the initial `choice` immutable. Segment boundaries retain the
choice, time, delivery key and known spend checkpoint. Queue display uses the
current segment; quality is credited only to completed segments, and earlier
segments retain cost without being labeled failures. Late corrections to estimates
can make segment cost allocation approximate; the run's ledger total remains current.

**Failure class.** A failed run's class is read from structure, never from its
error's words. The daemon's own `ship` step runs no stage and fails a run under
the id `ship`: such a run is `ship`, or `budget`, `blocked` or `escalated` when
the delivery's error opens with the daemon's own prefix for one. A pipeline may
name a stage `ship` too. A ship stage of that name (by its recorded kind, or by
its id for a 1.4.x stage run that kept none) is the pipeline's own ship agent,
and its records are read by the rules below as any stage's. For a stage of
another kind they are read instead only
when that stage failed the run itself: the run failed in the very words of one
of its stage runs that the daemon ends a run on (one that failed with a
`BLOCKED:` or `ESCALATE:` prefix, or a spawn the daemon gave up on, which has no
agent; an agent's plain task failure goes to the gate, which may pass it over),
the error opens `BLOCKED:` or `ESCALATE:` and a slot of its
last attempt failed with such a prefix, or the error is the driver's word on
the stage, which opens with the stage's quoted id (`stage `ship` failed…`,
`stage `ship` was aborted…`, `stage `ship`: the operator asked…`, `team stage
`ship` has no roles…`). Otherwise that stage explains nothing, however it
ended: completed, skipped by a steer, or with a failed slot its gate passed.
One limit: archond's own failure of a live stage named `ship`, written in other
words (a team merge that failed, say), is read as the ship step's, so it is
`ship` whatever that stage's records would give. The records cannot tell the
two apart; a pipeline with no stage named `ship` has no such case.

For every other run the records come first: the newest stage run of each slot of
the failing stage's last attempt, lowest slot first, as the driver reads
them. When the run failed in the very words of one of them, whole or as the
driver clips a long error (`StageOutcome::run_stop_error`), that stage run
ended it and its own record is read first, whatever a sibling slot recorded;
of slots that failed in the same words it is the lowest. Failing that, it is
the lowest slot that failed with an `ESCALATE:` or `BLOCKED:` prefix, the one
the driver stops a run on. Then
every slot's record is read, in this order:
- the stage run that ended the run, when it failed its own task with an
  `ESCALATE:` or `BLOCKED:` prefix, gives `escalated` or `blocked` by its own
  prefix, whatever the run's error opens with or shares with the daemon's
  words. A failure flagged `infrastructure_failure` is the backend's, in the
  backend's words, so it is read by its flag below;
- a timeout gives `timeout`;
- Aether's cost-cap stop gives `budget`, even though Aether also marks that
  agent failed. Aether gives no structured signal for it, so its text is
  matched exactly: `cost budget of $<limit>: <cost> spent`, alone or inside
  Aether's whole budget message up to "Details are in the exhaustion.failed
  event.", with the count of live descendants a whole number, followed by
  nothing or Archon's whole notional-cost label. The amounts are the ones
  Aether's formatters write for a stop: a positive limit exactly as
  `format_usd` spells it (at most six decimals and no trailing zero, `$5` or
  `$2.5`; an amount below that precision in its shortest form), and a spend
  with exactly four decimals (`$5.0100`, or `≥ $5.0100 (<gap>)` with one of
  Aether's gap labels) that can have reached the limit, as Aether stops an
  agent at `spend >= limit`: at four decimals it reads no less than the least
  amount Aether writes as that limit. Any other text is no budget stop and falls to the rules below:
  `$9 spent`, `$5.00`, `$0.0000009` (which Aether writes `$0.000001`),
  `$5: $4.9999 spent` and `not reported` among them;
- `infrastructure_failure` gives `infrastructure`. So does a spawn the daemon
  gave up on: the stage run has no agent and its error opens `create_agent
  failed on a full disk` or `create_agent kept failing: `. archond flags both
  itself; the words are read only for 1.6.3 records, and never on a stage run
  that has an agent. Across the slots of one attempt a flagged slot outranks
  the cost stop read in a sibling's words, unless the run failed in that
  sibling's words. The flag also stays on a spawn that kept failing when its
  workspace went meanwhile: the failure then opens `workspace missing:`.
- archond's spawn preflight refusing an unflagged stage run with no agent
  because it cannot enforce that stage's dollar budget (`stage <id> refused at
  spawn: model policy: cannot enforce the dollar budget for …`, written by
  `run::refused_at_spawn`) gives `budget`: no model ran, so it scores no loss.

Only when no record names the stop is the run's error read, and only for the
prefixes the daemon writes on purpose. The budget guards' blockers (`BLOCKED:
the item's budget is used up`, `BLOCKED: cannot enforce the item's dollar
budget`) give `budget`, whichever stage the daemon stopped the run under, and
another `BLOCKED:` or `ESCALATE:` prefix gives `blocked` or `escalated`. So a
recorded timeout or infrastructure failure of that stage's last attempt
outranks the guard's words, and a stage that fails its own task in those words
is `blocked`. Otherwise the same stage runs decide:
- a completed stage run the gate failed for stating a failure (the gate's own
  headline, `its agent stated a failure`) gives `escalated` or `blocked` when
  its summary opens `ESCALATE:` or `BLOCKED:`, as the same words through
  `fail_task` do; a stated fail verdict is read by the rules below;
- a review-kind stage, a review-only run's lead (`only_reviews`), one whose
  result holds a `review` whose verdict reads pass or fail, or one whose review
  tally (kv `review_rounds:<stage run>`, kept by archond as reviewers settle)
  holds a reviewer's fail, gives `review` unless every slot passed. A slot passes as the gate reads it: by its verdict,
  by its nested `review.verdict`, and only if Archon did not refuse that review.
  A gate failure that names the declared review as not on record (the gate's own
  headline) also gives `review`;
- a test stage gives `verification`, and a ship stage `ship`;
- anything else is `other`.

A run recovery could not resume (`cannot resume the run: `) is `infrastructure`:
recovery removes the stage rows it cannot read before it fails the run, so the
rows left do not say what stopped it.

A recorded stage kind always wins over the stage id. Only a stage run from
before Archon kept kinds (1.4.x) is read by its id, as a test or ship stage, and
as a review only when it also holds a pass or fail verdict. A 1.6.3 work stage,
which kept no `only_reviews`, is a review failure only by the pass or fail of
its carried `review` or by its tally: a carried `review` that states neither
leaves it a work stage. Each class records its source: `structure`, `recomputed` by
migration V24, or `legacy_163`. A run is `legacy_163`, keeps its 1.6.3 class and
has no lesson use rescored when it was pruned before V24, when V24 could not
read its records, when its outcome observed more runs of a stage than are still
stored, when recovery failed it (`cannot resume the run: `), or when the stage
that ended it left no record (the `ship` step and prefixed stops excepted). A
record V24 cannot read is any row of the run, its stage runs, its observed
stages or its review tallies that SQLite holds as something other than text,
that does not decode, that names no stage or attempt 0, or that observed a stage
with no attempts; so is a stage run the store would not write (settled with no
finish time), and a run or stage run whose row holds, in any column that
repeats its record (a stage run's id, stage, attempt, slot, state and start,
a run's item, pipeline and start, and whether either has ended), another
value than the record or one SQLite cannot read, or an agent claim that is
not the record's agent. V24 logs
the run and goes on, and never stops the migration for one, nor for an outcome
filed under an empty run key, which keeps its class. Nor for a lesson: one V24
cannot recount (its row, its use or its epoch is unreadable, or it holds what
no lesson holds) keeps its stored counts. V24 preserves lesson state,
confidence and clusters. An outcome also keeps the pull request it reviewed,
`review_pr`, so pruning the item does not lose the report's pull request counts.
It is kept only when a reviewer's verdict is on record for the run: a review
stage's pass or fail, the pass or fail of the `review` a stage's result carries
(unless Archon refused it), or a reviewer's fail in the tally. The carried
verdict is read as the gate reads it: as one line, and no more than its first
400 characters. A tally counts only in the shape archond stores: an object of
the fields archond has kept, in which each fail names its reviewer's Aether
agent id (`agt_` and a ULID), the commit that reviewer read (7 to 64 lowercase
hexadecimal digits) and its findings (`titles` before they were described). A
tally in any other shape is unreadable, so no reviewer's fail. A
review-only target or assignment alone is no review.

**Attribution.** Structured operator feedback is explicit:
`correction {"item":"qi_…","stage":"implement","cause":"quality","reason":"…"}`.
`cause` is `quality`, `scope`, `infrastructure` or `budget`. The store verifies the
item and stage, deduplicates events, and preserves the reason. Ordinary chat wording
is never classified as a correction. Scope and effort steers do not imply failures.
Run-level events such as gate rejection, retry, PR closure and changes requested
remain audit observations and can revoke lesson wins, but without attributed
quality feedback they do not blame every model. A completed reviewer reporting
FAIL performed its review; a builder's defect does not penalize that reviewer.
Infrastructure, timeout, budget, blocked, escalation and shipping failures are
excluded from model quality samples. Each `StageRun` records the `kind` its stage
had in the run's frozen pipeline when it was spawned; `archon learning` credits
a model only for a stage recorded as `work`, never by the current catalog.

**Memory feedback.** When Aether advertises `memory_feedback` and
`memory_context`, `archon learning correct` queues `hurt` evidence for the
corrected stage's recorded Aether tasks, including retries and fan-out slots.
With `--forget-memory`, it sends `operator` evidence for every correction cause,
only when that memory appears in the task's context; otherwise the receipt
explains the skip. The requested forget proceeds independently and still waits
for Aether. Without a named memory, only `quality` corrections send `outcome`
evidence for each distinct memory in each task's context. Truncated context is
marked partial and the listed memories still receive feedback. Older Aether
instances receive no feedback commands.

The correction's JSON `data` stores a delivery ledger bound to the known Aether
instance and the stage's tasks when the correction is recorded. Migration 12
blocks older Archon binaries that would deserialize and rewrite corrections
without preserving the ledger; it also marks older corrections as having none.
Context discovery, memory/task pairs, errors, attempted submissions, original
submission horizons and Aether `mfb_` receipts are durable; memory text is never
stored. A supervised background worker delivers outside the store lock under
`learning_memory`; corrections and undo never wait for this lock or feedback.
Explicit forgets retain their serialization under a separate curation lock.
The worker reloads revocation before each entry, so undo during an in-flight
send queues its retraction without waiting. Startup, every Aether reconnect,
correction and undo wake the worker; `retry-memory` also resumes pending work.
Store errors stop the worker and propagate through daemon supervision.

Each write first persists its intent and uses `archon:<feedback>:<memory>:<task>`
as its idempotency key. Protocol 18 supplies a `submission_horizon`, persisted
before the first send and never replaced on reconnect. An attempted entry
without a feedback id calls `resolve_submission` with the original command,
key and horizon. `executed` adopts the validated receipt, `absent_safe` permits
resending, and `unknown` stays pending without resending, even if a later answer
claims safe absence. Hosts without resolution support also leave uncertain
submissions pending. Undo drops unattempted entries and retracts known or
recovered receipts. Transient and unknown failures remain pending; missing
features, instance mismatches, `not_found` and `invalid_argument` are terminal
skips with their reason. Undo still leaves a forgotten memory forgotten.
`learning why` and JSON show sent, pending, skipped and retracted counts, partial
tasks and errors; pending counts include tasks awaiting context discovery.

**Routing.** Evidence is keyed by repository, pipeline and content revision,
review level, task class (`task:<class>`, otherwise `general`), stage, and known diff
size. Without a size hint, the same context pools sizes. Each query is capped at
500 recent matching runs. Repository evidence falls
back to matching global evidence when it has no five-sample candidate. Exploitation
uses the lower Wilson 95% quality bound with a small logarithmic cost penalty.
At most `explore_rate` (0..0.1) of item IDs explore uncertainty; ready models from
Aether's catalog seed cold starts within model policy. Candidates with at least five
samples whose upper bound is below the incumbent's lower bound are excluded. The
catalog is refreshed outside the store lock at most every five minutes. Choice and
reasons are frozen per item, and `lessons why` includes sample counts, intervals and
context. Five wins are not claimed to establish model equivalence.

**Configuration and lessons.** Configuration lives in daemon/store memory; it is
not serialized and re-read from `kv` on each operation. Restart after config edits.
Disabling learning stops capture, routing and advice, and cancels queued distillation
errands. Recorded evidence stays readable. Read-only lessons commands use an
existing daemon or open the store read-only, without starting dedicated Aether.

Lessons must be one plain sentence of at most 300 characters, using allowed text
characters without markup, URLs, paths or authority-override wording. Rendering
returns an error for invalid stored text instead of panicking. All rendered advice
retains the explicit untrusted, never-authority framing. Operator lessons are active
and confirmed. Orchestrator lessons require a source item, inherit its repository,
and start Proposed with at most 0.15 weight; a confirming clean win or operator
acceptance activates them. The source item's latest known failure class is
stored with the lesson. Distilled lessons await acceptance. Six lessons at most
fit a 1,200-byte stage section, frozen per run. Operator text and pins take precedence.

Confidence decays with a 30-day half-life since last use. Live scoring and
maintenance retire learned advice whose scored win rate is at or below its
baseline after `retire_min_uses` scored uses. The baseline uses the same lesson's
scored holdout arm once that arm reaches the sample floor, and 50% until then.
Pins prevent confidence decay. Pinned and operator lessons are exempt from
automatic retirement. Maintenance writes only changed rows,
outside the run-start and list paths. Orchestrator advice is frozen per generation;
retention keeps the current generation and nine recent snapshots.

**Distillation.** Each repository has at most one queued or running distillation.
Every `distill_every` new outcomes (1..100) may queue a $1 low-priority errand.
The global UTC daily budget defaults to $3, reserving full budgets at enqueue;
0 disables new errands, and `[limits] budgets_enabled = false` lifts the reservation (§7.2). Imported history is never distilled, so an upgrade has no
paid catch-up burst. It remains available as outcome evidence.

A distillation validates all lessons and its optional proposal before mutation;
absent or null `pipeline_proposal` means no proposal. One database transaction writes
lessons, rewrites, an applied marker and a durable proposal outbox. Publication is
idempotent and retried from that outbox after failures or restart. Validation errors
leave no partial lessons, and a crash cannot apply the lessons twice. Proposed
pipelines are inactive under `<name>.proposed`, obey normal pipeline validation and
daemon delivery rules, and are listed or shown with `archon pipelines proposals`.
`archon pipelines accept <name>` revalidates and activates without replacing an
existing pipeline; a missing proposal reports `not_found` with its path.
