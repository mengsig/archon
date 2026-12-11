# Archon

Archon turns requests into reviewed pull requests. You describe the work to
one orchestrator agent; Archon queues it, runs each item through a pipeline
of agent stages (implement, test, independent review, fix loops) in its own
git worktree, and ships the verified commit itself. The daemon, not the
agents, enforces your budgets, model policy, required review and autonomy
ceiling. Agents run on [Aether](https://github.com/mengsig/aether).

![Illustrated Archon overview: one orchestrator directs mascot agents through a persistent backlog and built-in or your own TOML pipelines with stage prompts, with daemon guardrails, two ship modes and optional Lavish review pages, all running on Aether.](docs/assets/archon_graphic.svg)

- **Talk to one agent.** Chat in the terminal UI, send one-off requests from
  the CLI, or mention `@archon` on a watched GitHub repository. The
  orchestrator answers code questions from its own copy of your
  repositories and queues every change as an item.
- **Pipelines with real gates.** Fourteen built-in pipelines include a quick
  `direct` build with optional workers and a reviewed `adaptive` build.
  You can also define pipelines in TOML.
- **Daemon delivery.** `archond` checks the recorded tree and git identity,
  pushes the commit, and opens or reuses its pull request. A direct build
  opens a ready pull request. Atomic initiative members stay in draft until
  every member passes.
- **Steer without restarting.** Amend the brief, change a model, budget or
  deadline, or insert, remove or switch the stages still to run.
- **Stacks and initiatives.** An item that depends on another is stacked on
  its branch and restacked when the parent merges. A change across
  repositories is one initiative built to a shared contract.
- **Learns what passes.** Finished runs leave outcomes; Archon fills
  unplanned stages with the models that passed for the repository and
  hands agents short lessons, as advice that grants nothing.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/mengsig/archon/main/install.sh | sh
```

Linux or macOS. The installer puts `archon` in `~/.local/bin` and offers to
install Aether, which Archon needs. You also need git 2.38 or later, one
engine CLI ([Claude Code](https://code.claude.com/docs/en/quickstart) or
[Codex](https://github.com/openai/codex)) that you have logged in to, and
the [GitHub CLI](https://cli.github.com/) for pull requests.
[Lavish](https://github.com/kunchenguid/lavish-axi) review pages are
optional. Run `archon update` for the whole upgrade. It updates Aether and
hands over the daemons and orchestrator. Bare `archon` offers the same
upgrade when a newer release exists. The first Aether start after a schema
bump can take minutes to back up and migrate the store. Archon shows its
startup progress while it waits. See [Installing Archon](docs/install.md)
for other installation methods and dependencies.

## Quick start

Install Archon, log in to your engine (run `claude` once), then run
`archon` in a git checkout:

```sh
cd your-repo
archon
```

The first run offers, one yes/no question at a time, to set up Archon's own
Aether, to register the checkout (`--ship pr` when it has an `origin`, else
`local`) and to run the doctor on the result. Nothing is changed without
your yes; `ARCHON_NO_WIZARD=1` skips the offer, and without a terminal
`archon` prints the one command still missing instead of asking. Shipping pull
requests needs `gh auth login` and a git name and e-mail. The same steps by
hand: `archon setup`, `archon repo add . --name example --ship pr`,
`archon doctor`. Setup and the doctor check that the orchestrator's model is
listed by Aether and its engine is logged in; when it is not, they name the
login command (for example run `claude` once) or a logged-in engine to choose.
If the orchestrator's model is missing from `archon aether
models`, [choose another](docs/configuration.md#select-an-available-model).

`archon` opens the terminal UI on the orchestrator. Ask, for example:

> In repository example, add a short guide to the existing test commands, with one reviewer. Run each command it names and open a pull request. Do not merge.

The orchestrator queues it on `adaptive` at review level `standard`: a lead
writes and checks the guide, has it reviewed independently, and Archon ships
it; the orchestrator reports the pull request. Answer its questions in
place. `/quit` leaves and the work continues. `archon say "…"` sends one
request and exits, and `archon chat` is a line chat for SSH and scripts.
Chat and the commands that change state start `archond` and Archon's own
Aether instance when needed; read-only ones such as `queue`, `repo`,
`questions` and `status` do not ([which commands start
archond](docs/guide.md#which-commands-start-archond)).

## Get started in the chat

After the first run, set everything else up by asking the orchestrator.
When it needs your yes, archond asks a numbered question and you reply
`/answer <n> <answer>`:

```text
you:     Register ~/code/foo as foo, ship pull requests, base branch main.
you:     For foo, use the adaptive pipeline by default.
archon:  Q3: Change repository "foo"? … Reply yes or no (or /answer N yes).
you:     /answer 3 yes
you:     In foo, fix issue #12.
you:     From now on, review anything that touches foo's auth/ strictly.
```

Watch the work with `/queue`, `/item <id>` and `/status`, merge with
`/merge <id>`, see what waits with `/questions` and proposed lessons with
`/lessons`, and watch a repository's GitHub issues with `/watch <name>`.
Plans and reports open as [Lavish](https://github.com/kunchenguid/lavish-axi)
review pages where you comment in place. [Get started](docs/getting-started.md)
walks through each step: repositories and their settings, the queue,
standing directives, Lavish, GitHub, questions and lessons.

## How it works

- **Item:** one queued task with a brief, priority, dependencies, model
  plan, budget and optional repository.
- **Pipeline:** the stages an item runs, each an agent with its own prompt.
  A **gate** holds the run on stage verdicts or your approval, and can send
  it back to fix.
- **Build modes:** `direct` is the quick build: a lead builds, alone or
  with workers, with no review, and Archon opens a ready pull request.
  `adaptive` is the high-quality build, reviewed at the item's level. Risky
  work (concurrency, locking, security, migrations, public APIs, CI) and
  anything that needs review goes to `adaptive`.
- **Review level:** `none`, `standard` or `strict`. With no pipeline named
  an item runs `adaptive` if it asks for `standard` or `strict`, `direct` if
  it asks for `none`, and with no level the repository's or configured
  default pipeline, else `direct`. `adaptive` and `swarm` delegate the
  reviewers the item's level asks for: none, one by default, more at
  `strict`.
  The level never applies to `direct`: it always runs at `none`, and a
  higher level on it is refused. Any other pipeline's level follows its
  gated stages, not a reviewer count: a gated review or test stage makes it
  `standard`, both make it `strict`, so `refactor` is `strict` with one
  reviewer.
- **Delivery:** in `pr` mode `archond` pushes the run branch and opens a pull
  request, and the item succeeds once that pull request is open. It does
  not wait for your CI or repair a failing check: ask for a fix, or run
  `archon queue retry <id> --append "…"`, which delivers into the same pull
  request.
  With `merge = auto` GitHub merges once its checks allow. Otherwise
  `archon merge <item>`, or asking the orchestrator and confirming, merges
  it at the reviewed commit; a repository's `grant_merge` skips the
  confirmation.
- **Local mode:** with `ship = local` nothing leaves your machine. The item
  succeeds when its commits are on its run branch, and the Done notice names
  the branch, the repository, the diffstat and the next commands.
  `archon diff <item>` (`/diff` in the chat) shows what changed;
  `archon merge <item>` (or asking the orchestrator and confirming) then
  fast-forwards the base branch to the reviewed commit and keeps the branch.
  It is refused, changing nothing, when the base moved, when the branch
  shares no history with the base, or when the base is checked out with
  local changes. After the base moved, `archon queue refresh <item>` queues
  a refresh: it merges the base into the branch, runs the checks and has the
  result reviewed. Once the refresh succeeds, `archon merge <item>` lands its
  reviewed commit; no retry is needed. A commit nobody reviewed still blocks
  the merge until a retry reviews it. It never forces or merges, and
  `grant_merge` skips the confirmation as it does for pull requests.
- **Risk label:** every pull request Archon opens or updates carries one
  label, `risk: low`, `risk: medium` or `risk: high`, and a "Risk" section
  at the top of its body that says why, with the evidence. Low may be
  merged with no human review; medium needs one human reviewer and no
  agent merges it; high needs two who read the functional code. The label
  is advisory: Archon merges, gates and reviews nothing by it. See
  [risk labels](docs/guide.md#risk-labels).
- **Initiative:** a member item per repository, one shared contract, and
  pull requests linked to each other. An atomic initiative keeps them
  drafts until every member passes, then marks them ready together. That
  is not an atomic merge: you merge the set, and `merge = auto` is refused.
- **Autonomy:** five knobs (review, proposal, report, merge, tools) that the
  orchestrator sets per item, never above the ceiling only you can raise.

| Pipeline | Stages | Independent checking |
| --- | --- | --- |
| `direct` | the quick build: a lead, alone or with workers, implements, checks and commits a fix, a feature, tests, docs or an upgrade | none; a review level never applies |
| `adaptive` | one lead builds, delegates and integrates | as the item's level asks; one reviewer by default |
| `swarm` | a strong planner splits the change into tasks, cheap workers build them in parallel, a strong lead integrates | as the item's level asks; one reviewer by default |
| `refactor`, `performance` | baseline or measure → change → verify → review | a test gate and one reviewer |

`agent-testing`, `e2e-testing`, `e2e-strict`, `release-journey`,
`code-audit`, `design-doc`, `ask` and `errand` test, audit, design and
answer without shipping. `review` reviews
someone else's pull request, a fork's included, without pushing to it; its
pass is what lets `archon merge` merge that pull request. See the
[pipelines in the guide](docs/guide.md#pipelines), and
[write your own](docs/PIPELINES.md#quick-start-add-a-pipeline) for every
repository or for one, such as the
[`team-pr` example](docs/examples/pipelines/team-pr/pipeline.toml) of a plan,
a backend and frontend team, an e2e gate and a review.

## Everyday commands

| Command | Purpose |
| --- | --- |
| `archon` / `archon say "…"` | Open the terminal UI, or send one request |
| `archon status` | Health, capacity, spending and waiting work |
| `archon queue list` / `queue show <id> --full` | Items and their stage results |
| `archon queue steer <id> --note "…"` | Change a running item without cancelling it |
| `archon queue retry <id>` / `queue cancel <id>` | Run an item again, or stop it |
| `archon questions` / `archon answer <n> "…"` | Answer what the agents ask you |
| `archon merge <id>` | Merge a delivered pull request at its reviewed commit |
| `archon log --item <id> --follow` | Follow one item's events |
| `archon cost --since 7d --by repo` | Spending by repository |
| `archon remote setup` | Use Archon from your phone: [served through Aether](docs/remote-setup.md) over Tailscale |

An item id's unique prefix works too. The [user guide](docs/guide.md) covers
the rest, and [queue scripting](docs/queue-scripting.md) enqueues from files.

## Configuration and safety

`~/.config/archon/config.toml` on Linux (`ARCHON_CONFIG_DIR` overrides it)
sets the orchestrator's model, an optional model allowlist, limits and
budgets, autonomy defaults and ceiling, and worktree cleanup; a
repository's `.archon/config.toml` can narrow them. See the
[configuration reference](docs/configuration.md).

Agents cannot raise the ceiling through MCP. Merging is manual unless both
the ceiling and the item allow it. Worktrees are not sandboxes, but the
daemon's own git (delivery, restacking, worktree removal) runs no hook,
filter, merge driver or fsmonitor that a repository or worktree configures;
its push and fetch use your global git config and `GIT_SSH_COMMAND`. Budgets
act on recorded usage, which can arrive late, so they are not prepaid
limits. The GitHub watcher accepts only human writers, maintainers or
admins, and only logins you configure carry your authority, which archond
verifies itself ([operator authority](docs/operator-authority.md)). Read
[SECURITY.md](SECURITY.md) and the
[GitHub watcher guide](docs/github-watcher.md) before widening access.

## Contributors

- [@mengsig](https://github.com/mengsig): maintainer
- [@devGunnin](https://github.com/devGunnin): maintainer
- [@Markfds01](https://github.com/Markfds01): fix for the ship-stage "one URL"
  panic on git older than 2.46 (#185, #186, landed in #189)

Contributors are listed by GitHub handle, and the list is maintained by hand.

## Documentation

[Get started](docs/getting-started.md) · [User guide](docs/guide.md) ·
[Install](docs/install.md) ·
[Configuration](docs/configuration.md) · [Pipelines](docs/PIPELINES.md) ·
[Queue scripting](docs/queue-scripting.md) ·
[GitHub watcher](docs/github-watcher.md) ·
[Remote access](docs/remote-setup.md) ·
[Operator authority](docs/operator-authority.md) · [Architecture](docs/ARCHITECTURE.md) ·
[Upgrading](docs/upgrading.md) · [Troubleshooting](docs/troubleshooting.md) ·
[Every page](docs/README.md)

Project version: **1.7.1**. Licensed under [MIT](LICENSE). For development,
see [CONTRIBUTING.md](CONTRIBUTING.md).
