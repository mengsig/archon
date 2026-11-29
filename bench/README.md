# archon-bench

`archon-bench` compares Archon, plain Aether, Claude Code and Codex on the
same suite. See [the benchmark architecture](../docs/ARCHITECTURE.md#15-benchmarks)
for the trial lifecycle.

## Use the external suite

Bench runners and bench authors use a local suite checkout outside every
Archon product worktree. Pass its task directory with `--tasks` before the
subcommand. The directory must contain one subdirectory per task, each
with a `task.toml`, fixtures and a grader. `list`, `verify`, `run` and
`smoke` require this path. `report` works from saved results, and
[`swe`](SWE.md) uses Aether's own suite.

```sh
suite="$HOME/.local/share/archon-bench-suites/bench/tasks"
cargo run --locked -p archon-bench -- --tasks "$suite" verify
cargo run --locked -p archon-bench -- --tasks "$suite" run --dry-run --trials 1
```

`verify` runs graders with no model calls. It requires the untouched fixture
to fail, the reference to pass, and any optional naive variant to fail.
A dry run prints task prompts and command lines for bench operators and
starts no trials. Keep that output with the suite.

The Makefile passes `ARCHON_BENCH_TASKS` as `--tasks`.
`BENCH_ARGS` supplies options for the selected subcommand.

```sh
ARCHON_BENCH_TASKS="$HOME/.local/share/archon-bench-suites/bench/tasks" make bench-verify
ARCHON_BENCH_TASKS="$HOME/.local/share/archon-bench-suites/bench/tasks" make bench BENCH_ARGS='--dry-run --trials 1'
```

For a live suite run, supply the arms, trial count and budget. The daemon arms
need the private setup described below. This command runs one trial per task
on the Claude CLI arm with a $10 admission budget.

```sh
ARCHON_BENCH_TASKS="$HOME/.local/share/archon-bench-suites/bench/tasks" make bench BENCH_ARGS='--arms claude --trials 1 --max-usd 10'
```

New output defaults to `${XDG_DATA_HOME:-$HOME/.local/share}/archon-bench/results`.
Keep overrides passed via `--results-dir` outside product worktrees. Re-render
a saved run with `archon-bench report <results-directory>`. The suite archive
also holds historical reports. Keep per-task reports and trial logs there
or in a separate private results directory.

## Arms

| Arm | What runs |
|---|---|
| `archon` | A private `archond` per trial, with the fixture registered. The prompt is sent as an operator message, and Archon's orchestrator picks the pipeline, plans work items and runs its stage agents (implement, review and so on). |
| `aether` | One Aether leaf agent (`create_agent`) with the prompt, without delegation. |
| `claude` | `claude -p … --dangerously-skip-permissions`. Claude Code keeps its built-in Task subagents. |
| `codex` | `codex exec --dangerously-bypass-approvals-and-sandbox` on `gpt-6-luna` by default. |

Every arm gets the same prompt, effort and time limit (the task's
`timeout_minutes`, which `archon` and `aether` both apply from the same value),
with tool permission prompts bypassed. `archon`, `aether` and `claude` use the same model.
`archon` and `aether` run on the same Aether daemon.

What each arm is told about the limit: the prompt never states it. Only `archon`
is also given it as an item `deadline` (daemon protocol 27), two minutes (at most
a quarter of the limit) before the bench's kill so hand-off can finish; stage
agents spawned after it is set see it in their contract. `aether`, `claude` and
`codex` get no limit and are only killed at it. The orchestrator, not the bench,
queues the items, so the bench sets the deadline on each one it observes (a poll
every 5 seconds): a stage spawned before that first poll keeps its stage window,
and an item first seen after the deadline is not bounded and is counted in
`unbounded_items`. A daemon below protocol 27 is sent nothing. This client
requires the daemon's exact protocol, so such a daemon is reached only by a bench
built from its own release; `archon_limit` in `results.jsonl` records `passed`,
the deadline's offset, `unbounded_items` and the protocol.

Live test and benchmark runs use `claude-code/claude-haiku-5-5` or
`codex/gpt-6-luna` under the operator's model rule. Plain `run` defaults to
Haiku for `archon`, `aether` and `claude`, and Luna for `codex`; these defaults
are independent of local daemon configuration.

## Isolation and anti-gaming

- Each trial starts from a fresh copy of the fixtures, `git init`ed with one
  commit tagged `bench-base`. The copy lives in an unguessably named directory
  under `~/.local/share/archon-bench/work`, outside the checkout, inside a
  traverse-only run directory.
- Hidden tests, reference solutions and rubrics are copied in only at grade
  time, into a separate copy. By then the agent and every process it started
  have stopped.
- Agent processes lose every environment variable and `PATH` entry that points
  into the checkout, the task suite or the results. `GIT_CEILING_DIRECTORIES`
  stops git from walking up out of the workspace.
- Test graders restore the visible tests from the task, not from the agent's
  repository. They require the runner's own summary to show no failures and a
  minimum number of passing tests, so deleted, skipped or disabled tests fail.
- Rubric graders need related facts within a window of each other and cap the
  answer length, so keyword dumps fail.

## Grading and statistics

- **Success** is the hidden grader's verdict. For `aether`, `claude` and
  `codex` it grades the workspace, including uncommitted changes. For
  `archon` it grades each work item's run branch merged onto `bench-base`.
- **Timeouts** keep the verdict above, deadline included. `archon` leaves its
  cancelled items out of it, so the last committed branch of each item
  cancelled at the deadline is also graded in a separate copy and reported as
  *graded on timeout* (`graded_on_timeout` in `results.jsonl`, its own table
  in `summary.md`, a CSV column in the history). It shows a slow but correct
  solution and is never counted in success, pass@k or the score. The other
  arms already grade the workspace as it stands at the deadline.
- **Infrastructure failures** are trials that failed with a harness error: a
  provider limit, a crash or a grading failure. They say nothing about the
  model or the arm, so they are left out of every number and listed on their
  own.
- **Wall time** runs from handing over the prompt until the arm finished.
  Archon's daemon start-up and the quiet window that detects it has finished
  are excluded.
- **Tokens** are input (including cache reads and writes) and output tokens
  over every agent of the trial. For `archon` that includes the orchestrator
  and all stage agents.
- **Cost** is the API-equivalent total: billed dollars plus Aether's
  estimate of unbilled usage, such as Codex turns since Aether 1.0.9. An arm
  that reports neither is priced at the list prices given with `--price`.
- **Operator messages** count what the operator has to read:
  - one final result for `claude` and `codex`;
  - the assistant messages of the `aether` agent;
  - the default-visible chat lines for `archon`.
- Every value is the mean ± sample standard deviation over graded trials.
- **pass@k** uses the unbiased estimator 1 − C(n−c, k)/C(n, k) per task,
  averaged over tasks. k is the fewest graded trials any (task, arm) cell has.

## Private sandbox for daemon arms

Build `archon` and `archon-bench` from the checkout being measured. Choose a
fresh sandbox under `${XDG_DATA_HOME:-$HOME/.local/share}/archon-bench`. Start
its Aether daemon with its own configuration and data and the benchmark's
Archon MCP registration (`archon setup --print`). Configure the daemon and
the runner with the private paths below.

- `AETHER_CONFIG_DIR`, `AETHER_DATA_DIR`, `ARCHON_CONFIG_DIR` and
  `ARCHON_DATA_DIR` to four existing, distinct directories in the sandbox.
- `ARCHON_SOCKET` to the private archond socket. Pass the private Aether
  socket to the runner with `--aether-socket`.
- `PATH` so that the sandbox's copied `archon` comes first and can be found
  by the MCP proxy. Pass the same binary with `--archon-bin`.

Use these private settings for every diagnostic. Ordinary Archon CLI commands
can autostart a daemon against operator data if run with default settings.
The runner starts and stops a private archond for every Archon trial. Stop
the sandbox Aether daemon after the run. The external archive's smoke
documentation contains a complete sandbox setup example.

`run --dry-run` and `smoke --dry-run` can print a plan before you have a
sandbox. They probe daemon sockets only when the sandbox preflight passes.

## Quality smoke gate

`smoke` reads the fixed roster from `smoke-tasks.json` in the suite directory.
The file contains four unique task IDs in sorted order. The gate runs one
serial trial per task and arm (Archon and Aether), on Haiku at medium effort
by default with a $7 admission budget. It checks Archon's pass count against the measured baseline and
requires complete, priced evidence within budget. Missing, duplicate,
timed-out and infrastructure-error trials fail the gate.

```sh
ARCHON_BENCH_TASKS="$suite" make bench-release BENCH_ARGS=--dry-run
archon-bench --tasks "$suite" smoke --archon-bin "$sandbox/bin/archon" \
  --aether-socket "$sandbox/run/aetherd.sock"
```

The default baseline is `smoke-baseline.json` in the suite directory. Use
`--baseline` for another model's measured baseline and match its model and
effort. For a new baseline, use `smoke --bootstrap` with the private sandbox.
A complete, priced run within budget with at least one Archon pass writes
`candidate-baseline.json` in its results directory. Review the evidence and
provenance before promoting it in the local suite repository and setting
`candidate` to `false`. The runner leaves baseline files untouched.

`--max-usd` stops admission after completed spend reaches the limit. The
gate also checks total spend at the end. An in-flight trial may exceed the
limit. To check a saved run without a model call, use
`archon-bench --tasks "$suite" smoke --check-results <results-directory>`.
This rerenders reports in place, so use a copy of any archived run.

### Pipeline and review reports

Reports now include disjoint **whole-trial** pipeline and review-level
buckets for Archon, including pass rate, cost and wall time. A trial with
multiple pipelines or levels appears in one `mixed: ...` bucket, so its cost
and verdict are never attributed separately to every work item. These are
observational associations, not measurements of review's causal effect.
Missing capture is `unknown (no capture)`; an empty captured queue is `no work (empty queue)`.
Missing review policy is unknown, never inferred as `none`. Older results
can recover metadata from their `archon-items.json` captures when available.

To regenerate the aggregate history figure and CSV, pass saved snapshot
directories to `python3 bench/history.py`. A snapshot contains a
`chart.json` produced by the runner. Pass `--output` pointing outside the
product worktree.
