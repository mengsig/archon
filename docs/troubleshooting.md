# Troubleshooting

## Where archond's log is

A detached `archond` writes `archond.log` next to its socket: `$XDG_RUNTIME_DIR/archon/archond.log`, or `archond.log` in the data directory when there is no runtime directory. `archon daemon start` prints the exact path as `startup log: …`, and repeats it when the daemon exits before it listens. The file rotates, keeping the active file and three archives (`archond.log.1` …). `archon log` is something else: it shows the notifications and outcomes archond posted, not its own log lines.

## The daemon cannot start

If startup reports a locked store or daemon lock, inspect the reported holder and confirm which instance and work it belongs to before stopping it. On Linux, a single verified shared holder can be stopped and startup retried after a terminal confirmation. Multiple or unidentifiable holders, unsupported platforms, and non-interactive sessions need manual investigation; stop the owning process through its normal controls and retry `archon daemon start`. Do not delete a lock file or stop an unknown process.

If startup warns that free space is below `limits.min_free_gb`, it names the affected path and available space. Run `archon gc` to reclaim space; if archond cannot start, use `archon gc --offline`. These commands collect eligible data, so review `archon gc --preview` first when possible. Startup itself does not run gc as part of this diagnosis.

## An initiative is stuck

Inspect it with `archon initiatives list` and `archon initiatives show <id>`. These need a running daemon.

- **A member failed or was cancelled.** The initiative is `failed`. `archon initiatives retry <id>` re-queues the failed members and keeps the ones that succeeded.
- **The initiative should not ship.** `archon initiatives cancel <id>` cancels its unfinished members.
- **The initiative is `done` but a member runs again** (retried, refreshed or recovered after a restart). Queueing the member again reopens the initiative (`open`), so it never sits `done` with a member that is not `succeeded`. Its pull requests return to draft while any member is not `succeeded`; when every member has succeeded again the initiative is `done` again and the orchestrator is told once more. A member of a `cancelled` initiative cannot be retried alone: run `archon initiatives retry <id>`.
- **Maintenance of one initiative keeps failing.** Archon tells you once with a blocker notification and retries on every pass; other initiatives and items are not held back. The error text names what to fix, for example a member's repository or branch.

## The daemon stops soon after every start

Read `archond`'s log (the `archond stopped error=...` line names the failing task). A panic in the coordination pass is logged and retried on the next pass, so a single bad record no longer stops the daemon. If an older version panics at start (for example `assertion failed: !ready || passed` in `initiative_ship.rs`, issue #200), update Archon: the bad record needs no manual repair, and no offline tool to edit the store exists.

## A tool call answered `pending: req_…`

The daemon did not answer the change within the MCP call's 15 s budget, but may still carry it out, so do not repeat it blindly. Call `request_status` with that `req_…` id: it answers `applied` with the change's result, `failed` with its error, `pending` while it still runs, or `interrupted` if archond stopped during it. A change made with an `idempotency_key` can also be repeated with the same key and arguments: it is never applied twice, and the repeat answers with the first result or status. `request_status` only shows the caller's own requests, and finished ones are kept for 24 h.

## A notification says a daemon task failed

- **"restarted every time. Everything else keeps running."** One of archond's background tasks failed several times in a row and archond keeps restarting it. Run `archon doctor` and report its output if the notice comes back.
- **"switched off. Everything else keeps running."** The task failed too often and archond stopped it. `archon daemon restart` starts it again; if it fails again, report the output of `archon doctor`.
- **"A panic archond isolated leaves it running"** archond recorded a crash or panic in an earlier run and posts it once at the next start. The notice names the place and time. If archond is stopped, `archon daemon start` starts it, and the log lines before the crash are in `archond.log`.
- **"it is the config file of Archon before 1.0"** An old `archon.toml` sits in your config directory and is not read. Run `archon setup` to write the current commented config file, copy over the settings you still want (docs/configuration.md lists the keys), then delete the old file.

## Dispatch is held

- **"Its stages wait instead of failing"** An engine's login failed (expired OAuth token, revoked credentials, or a provider outage), so Archon holds that engine: its failed stages wait, nothing new starts on it, and other engines go on. This covers a task Aether fails with `provider_auth` or "Failed to authenticate" and an agent Aether suspends on its login. You get one alert per outage and a reminder every two hours; `archon status` shows `paused: engine ... paused for auth`. Archon checks the login on its own, at least every 5 minutes, wakes the waiting agents with their context once it works, and posts how long the engine was out ("Engine `claude-code` logs in again after 9 h 47 min out; 3 stage(s) that waited on it resume, woken agents with their context, and new stages start on it again."). A probe that fails, times out or is refused only leaves the engine held until the next check. If it does not come back, renew it: `claude /login` for Claude Code (or set Aether's long-lived token file from `claude setup-token`, see Aether's docs), `archon aether login <provider>`, or run the engine's CLI once. Nothing needs a retry.
- **"Dispatch is held:"** from the disk check. Free space is below `limits.min_free_gb`, or a write failed on a full disk. No new agent starts until space is back. Run `archon gc` to reclaim space.
- **"is above [limits] max_load_per_cpu"** (not a blocker; shown by `archon status` and `archon queue show <id>`). The host's load per CPU is over your limit, so nothing new starts and running agents finish. It resumes by itself once load drops; raise `max_load_per_cpu` under `[limits]` in your config (docs/configuration.md) to hold less.
- **"is below [limits] min_available_memory_gb"** (not a blocker). The host has less free memory than your limit, so nothing new starts. It resumes when memory is free again; lower `min_available_memory_gb` under `[limits]` to hold less.
- **"agents at once, but the caps now allow"** A team stage needs more agents at once than the caps permit, so it waits. Raise the cap named in the notice: `archon queue caps --max-parallel-agents <N>`, or set `max_per_repo` / `max_per_pipeline` in the config, or run `archon queue cancel <id>`.
- **"Blocked:"** An item was blocked because a dependency failed or was cancelled; the text ends with `dependency <id>`. Run `archon queue show <id>` on the item and on the dependency, then `archon queue retry <dependency>` or `archon queue cancel <id>`.

## A budget is reached

- **"No new work starts; running agents finish."** The daily or total budget is reached. Raise it: `archon queue caps --budget-daily <USD>` or `archon queue caps --budget-total <USD>`; the daily budget also resets at local midnight. `archon status` shows spend and caps.
- **"Daily budget reached"** / **"Total budget reached"** (not blockers) is what a waiting item shows in `archon queue show <id>` for the same hold; the next step it names is the matching `archon queue caps` command.
- **"the item's budget is used up"** One item spent its own budget and failed with `BLOCKED:`. Raise it with `archon queue steer <id> --budget-usd <USD>`, then `archon queue retry <id>`.
- **"cannot enforce the item's dollar budget"** Aether reported usage without a dollar cost, so the item's budget cannot be checked. Configure model pricing in Aether or pick a model that reports cost, then `archon queue retry <id>`.
- **"(notional cost:"** Aether stopped a Claude Code stage at the item's dollar cap, but Archon could not tell whether that login bills the dollars: Aether showed no fresh 5-hour or weekly usage window with headroom for it. Under a subscription the dollars are list price, not billed, so raise the budget with `archon queue steer <id> --budget-usd <USD>` or remove it, then `archon queue retry <id>`. When Aether does show those windows, Archon sets no hard cap at all. Its ledger budgets still count the reported dollars, though.
- **"and a budget:"** The item asks for a review that its budget forbids. Run `archon queue steer <id> --budget-usd <USD>` or change the item's review, then `archon queue retry <id>`.

## An item failed or cannot start

- **"Full detail: archon queue show"** Every failed item is posted as `Failed: <title> — <stage>: <cause>`. Run `archon queue show <id> --full` for the whole story; `archon queue retry <id>` queues it again once fixed.
- **"queues it again once fixed"** The item failed before any run existed (`could not start: …`). Fix what the text names, then run `archon queue retry <id>`.
- **"cannot resume the run:"** After a restart archond could not rebuild this run, for example because its pipeline no longer loads. Fix the cause, then `archon queue retry <id>`, or give it up with `archon queue cancel <id>`.
- **"create_agent failed on a full disk"** Aether's disk is full; Archon's had room. Free space where Aether runs, then `archon queue retry <id>`.
- **"refused at spawn"** The stage's model is outside your model policy. Change `[models]` in the config or steer the stage to an allowed model (`archon queue steer <id> --stage <stage> --model <PROVIDER/MODEL>`), then `archon queue retry <id>`.
- **"so the run does not go on beside them"** Aether refused to stop the agents a stage had delegated to. Run `archon aether agents` to see them, then `archon queue retry <id>`.
- **"still run in Aether after their cancel"** A stage ended, but its lead or agents it delegated to are still running. The item waits for them; `archon aether agents` shows them.
- **"merging the team's branches failed"** The branches of a team stage could not be merged. Run `archon queue show <id> --full` for the git error, fix the branch, then `archon queue retry <id>`.
- **"resumed … that Aether blocked for inspection"** (a progress notice) A command of the stage agent lost its outcome, most likely because aetherd restarted. Archon told the agent to check the state before repeating the command, and resumed it. Nothing to do.
- **"Aether blocked it for inspection … and refused to resume it"** The stage failed as infrastructure, and `limits.infra_retries` wakes or replaces its agent. If it fails again, `archon aether agents` shows the agent's state. Then `archon queue retry <id>`.
- **"has been held by Aether for N min with no approval, usage limit or credentials wait"** (an escalation to the orchestrator) Aether holds the stage for a reason it does not name. Archon keeps the stage running. Inspect the agent with `archon aether agents`, or steer, retry or cancel the item.
- **"so Archon stopped it instead of another round"** A stage's review failed three rounds in one attempt, so Archon stopped it and ended the run. The error lists the open blocking findings, the last failed head and the reviewers whose results hold them. `archon queue retry <id> --append "…"`, the append naming the head and the open findings, continues on the branch: earlier runs' reviews still count while the branch holds their heads, so the new lead delta-reviews its own commits and adds only the whole-change reads they lack. An `--append "…"` that moves the open findings to follow-ups accepts the head instead: the new lead then has the head read whole again, which stands on its own. To stop, leave the item failed. `--fresh`, or an amend or rebase of the reviewed commits, owes the whole review again.
- **"tries again on every maintenance pass"** Maintenance of one item or initiative keeps failing. The error text names what to fix, for example a repository or branch; Archon says nothing more until it passes.

## Shipping and GitHub

- **"has no `origin` remote to push to"** The repository has no `origin`. Add one, or set the repository's ship mode to `local` (`archon repo set <repo> --ship local`), then `archon queue retry <id>`.
- **"refused the push of"** `origin` rejected the push. Its branch rules or your access decide this; fix them, then `archon queue retry <id>`.
- **"Point `origin` back at"** `origin` no longer points at the repository the pull request's branch lives in, so nothing was pushed. Point it back, or queue the work again without `onto`.
- **"has no token for"** `gh` has no token for the GitHub login the repository runs as. Run `gh auth login --hostname github.com` as that user, or change it with `archon repo set <repo> --gh-user <LOGIN>`.
- **"was refused for want of access"** GitHub refused an action for lack of access. Fix the token or permission it names, then `archon queue retry <id>`.
- **"Review passed, post refused"** A `review` item passed, but the engine's approval refused its pull request comment, or its lead did not post it. Archon keeps the verdict and the comment, which `get_stage` of the review stage shows. Allow the post in the engine's permission rules, then `archon queue retry <id>`: while the pull request's head is unchanged, the retry posts the kept comment without a new review. Once the head moved, the retry is refused: queue a new `review` item to review the new head. **"post refused or unconfirmed"** means the lead's final report of the post could not be read and no comment is kept: check the pull request, and post the comment yourself or queue a new `review` item if it is missing.
- **"Auto-merge could not be enabled for"** The pull request is delivered but will not merge by itself. Merge it on GitHub, or run `archon merge <id>`.
- **"Not merged:"** A merge you or the orchestrator asked for was refused; the text after the colon says why. Fix that, then `archon merge <id>` again (`--ignore-checks` if the checks are the reason and you accept the risk).
- **"This is not a failure of the change; fix the GitHub Actions account or runners"** The pull request's checks never started. Fix GitHub Actions for the repository, then re-run the checks on GitHub.
- **"`origin` rejected the push as not a fast-forward"** Restacking a pull request found commits on GitHub that Archon does not have. Archon never force-pushes: merge `origin/<branch>` into the branch by hand, or push it yourself.
- **"Nothing was written, and Archon never rebases or"** A stacked item's parent merged, and merging the base into the item's branch conflicts in the files named. Run `archon queue refresh <id>`: an agent merges the base, resolves the conflict and updates the same pull request.
- **"over its merged parent merged"** Restacking an item over its merged parent found commits on its pull request that Archon does not have, so the push was refused. Archon never force-pushes: merge `origin/<branch>` into the branch by hand, then `archon queue refresh <id>`.
- **"is red at"** An integration branch fails its full check; a fix item is queued (`Queued fix item <id>`). Follow it with `archon queue show <id>`.
- **"merging it waits for the operator"** The integration branch is green and a pull request is open into the release branch. Run `archon promote <repo>`.

## The orchestrator or Aether is down

- **"Archon's own aetherd is not running, and archond could not start it"** archond retries every few minutes. `archon daemon start` tries at once and says what fails; `archon doctor` checks the setup.
- **"Archon revives it again in"** The orchestrator is stopped or failing, and the next automatic revival is that many seconds away; "Archon is reviving it now" means it is already due. `archon orchestrator` shows its state; `archon orchestrator restart` starts a fresh one now.
- **"Archon keeps reviving it, waiting longer each time"** The orchestrator stopped many times in a row. Its news is held until it recovers; item outcomes still appear. When the notice says its engine `is not logged in`, run the command it names (for example `claude` once), or set `[orchestrator] model` to a provider that is logged in; the next revival picks it up. Otherwise read `archond.log`, then run `archon orchestrator restart`.
- **"The orchestrator ended two consecutive turns on tool errors."** Archon already woke the orchestrator once with the first failure. The blocker names the tool and error from the next turn. Check that error before asking the orchestrator to continue. For an Archon MCP tool, `archon doctor` can check the server.
- **"minutes without a message, tool result or usage update"** The orchestrator's turn looks hung: for 30 minutes it sent no message, ran no tool and used no tokens. Archon nudges it, and if it still makes no progress 2 minutes later, interrupts the turn as Esc in its terminal would, so the messages waiting for it reach a fresh turn. A turn that keeps sending messages, tool events or usage updates, as one working through a long task does, is left alone.
- **"Operator mail waited on the orchestrator's turn"** You sent the orchestrator a message (chat or an `@archon` request) that it did not read, so Archon did not wait the 30 minutes. Once the message is 3 minutes old and the turn has made no progress for 3 minutes, Archon nudges the turn; if it makes no progress in the next 2 minutes, Archon interrupts it. A foreground command that is still running is first given 1 minute past the timeout it declared (at most 10 minutes), any other open tool call 4 minutes, so a long command under its own timeout is left alone. The fresh turn reads your message and a note naming the tool calls that were open, so it can check and rerun them. Archon interrupts at most once every 5 minutes, each time after a nudge, and posts this notice each time. A restart of `archond` loses none of this.
- **"so Archon interrupted it"** That recovery ran. If the orchestrator stays silent, or the notice says **"could not interrupt it"** (Archon tries again in 5 minutes) or **"no turn running"**, run `archon orchestrator restart`.
- **"Archon will not start the orchestrator:"** `[orchestrator] model` is outside your model policy. Change `[orchestrator] model` or `[models]` in the config, then `archon orchestrator restart`.
- **"Archon could not bring back the archon MCP server in Aether"** The orchestrator has none of Archon's tools. `archon doctor` shows the server's state; heal it by hand with `archon aether mcp refresh archon`, then `archon orchestrator restart`.
- **"could not restart the orchestrator to give it Archon's tools back"** The MCP server is back but the orchestrator did not restart. Run `archon orchestrator restart`.
- **"Aether is not naming the agents that call Archon's tools"** Aether does not send caller names, so archond cannot tell the orchestrator from agents it delegated to. The notice gives the fix for your mode; restarting needs `archon daemon stop --aether`, then `archon daemon start`.
- **"record of replaced orchestrators was unreadable"** Archon reset its record of old orchestrators. Agents they delegated to may still run and their spend is not counted: check `archon aether agents`.
- **"Cancelled agent"** An agent was cancelled because it broke the model or depth policy, and the reason follows. Review `[models]` in the config if you did not expect it.

## An engine is not logged in

- **"is on PATH, so agents cannot run yet"** Neither `claude` nor `codex` is installed. Install one, log in by running it once, then run `archon` again.
- **"is not logged in: run"** (`archon doctor`'s `engine` check, `archon setup`, and the orchestrator's revival blocker) The orchestrator's engine has no login. Run the command it names, for example `claude` once, or set `[orchestrator] model` to the logged-in engine it suggests. Restarting the orchestrator does not help until then.
- **"aetherd runs a stale archon server"** (an `archon doctor` warning) Aether still serves the tools of an older Archon. Run the one command it names: `archon aether mcp refresh archon` for Archon's own Aether, `aether mcp refresh archon` with `--shared`.
- **"`archon aether login <provider>` if Archon needs it"** (an `archon doctor` warning) Archon's own Aether does not share your Aether credentials. Run `archon aether login <provider>` for the provider you use.
- **"Waiting for provider quota: every provider stage"** (not a blocker) Every provider the stage may use is out of quota or not usable. It starts once one has quota again. Name another provider or model with `archon queue steer <id> --model <PROVIDER/MODEL>`.

## A design session waits for you

- **"Open it to show the agent what to change"** (after "Design session ready: …") A Design stage's preview is live and the agent waits for your notes. Open the item in Archon Remote's design screen, add notes on the preview, then Finish and Confirm. See [design sessions](design-sessions.md).

## Processes left running after items finish

- **"compose stacks left by finished items"** (an `archon doctor` warning) A Docker Compose project still has containers, running or stopped, in the worktree of an item that ended or was pruned. archond tears these down when a run ends, before a fresh retry and before gc removes the worktree, stopping and removing the containers it found inside the worktree and then the project's networks, so this is a stack from before, or one whose teardown failed (the feed says why: **"Could not tear down the Docker Compose stack"**). Run the `docker compose --project-name <project> down --remove-orphans` it names. A project that **"runs from more than one item's worktree"** gets no such command, as it would stop every item's containers: `docker ps --all --filter label=com.docker.compose.project=<project>` shows where each runs, and `docker stop`/`docker rm` clear those of finished items. A fresh retry refused with **"a stack teardown is working in the worktree"** goes through once that teardown is done. archond removes volumes only for the item's own project `archon-<item>`, unique to its runs, by their label `com.docker.compose.project=archon-<item>` after `docker compose down --remove-orphans` from the files it started from, also when Compose cannot read the files or the containers were already gone (never through Compose's `down --volumes`, which removes a declared volume by its configured name whoever's it is), and keeps every other project's, since another checkout may share the project's name: `docker volume ls --filter label=com.docker.compose.project=<project>` lists a stopped stack's volumes, and `docker volume rm` removes those you no longer need. archond leaves alone any project that also has a container outside the worktree, and does nothing when `[worktrees] docker` is not installed or its daemon does not answer.
- **"beyond the … reports archond follows"** (an `archon doctor` warning) More `lavish-axi poll` processes run than archond has open reports: polls of a page archond no longer follows, or a second poll of one page. Run the `kill <pids>` it names. archond follows a report until its session ends, its item ends, a newer page of the same title replaces it, or 24 hours after it was shown, even while a gate waits on it (answer that gate in the chat, or `archon reports reopen` the page), and kills its polls when it stops.
- **A server a stage started is gone in the next stage** (Linux) When a stage ends and no other stage of its run is live, archond stops the processes the stage's agents left in the worktree, and says so in the stage's summary and the feed. A stage keeps a server for a later stage by starting it under `setsid` and writing its PID to `.archon/services/<name>.pid` in the worktree it works in (a team role's own): archond spares that process, the process group it leads and its descendants until the run ends, then stops what still runs from the worktree. A service that moved both its working directory and its executable out of the worktree is not found then: stop it by its PID. A process in the server's group that the server does not lead, such as a sibling started with `cmd &` in the same shell, is still stopped. A file that is not one PID above 1, a link, or more than 64 files keeps nothing beyond them, with a warning in `archond.log`.

## `archon tui` times out attaching

**"try `archon tui` again after Aether reconnects"** comes with archond's reason, such as `archond did not answer` … `within`: archond is up but its link to Aether or the orchestrator stayed unavailable for 5 seconds. Run `archon status` and `archon doctor`, wait for Aether to reconnect, then run `archon tui` again.

A failed orchestrator is not a timeout: `archon tui` opens the TUI on it, so its error is on screen, and `archon chat` exits with 1. `archon doctor` names the fix; when it is not a login, `archon orchestrator restart` starts a fresh one.

## `archon update` seems to hang

Run `archon status` to see the current step while either daemon is down.
An aetherd that is still alive can take time to back up and migrate its
store. Archon starts archond as soon as Aether answers and reports the
backup or migration progress when Aether provides it. You can close the
terminal while you wait.

- While archond drains a spawn, merge, delivery or delivery fast check,
  `archon daemon restart --now` advances it and
  `archon daemon restart --cancel` returns dispatch to normal. During an
  update, add `--keep-aether` to advance only if Aether stays running.
- **"Dispatch resumed. To restart now"** The drain expired. Run the command
  in the blocker. During a release handover it is `archon update --yes
  --requeue`.
- **"Update stopped at"** `archon status` shows the failed step and last
  observed components. Run `archon update --yes` to resume after addressing
  the reported error. Before handover or after archond releases a
  cancelled or expired drain, `archon update --yes --version <release>`
  switches to another release. `update.log` in the data directory holds
  the updater's full output. After a pinned
  downgrade the message names a kept copy of the updater instead
  (`<data>/update-worker/<version>/archon update --yes`): resume with it,
  since the older `archon` may not read the update's record.
- **"accepted the connection … but did not complete its handshake"** archond
  is up but did not answer within 5 seconds, so the update stopped before
  planning anything. Check `archon status` and the daemon log, then run
  `archon update --yes`.
- **"is now archon …, not the … this update installed"** Another install
  replaced `archon` while the update waited to resume, so the step stopped
  and started nothing. Reinstall the named release with the command in the
  message, then run `archon update --yes`.
- **"another update, to …, is running"** `archon update --version` found an
  update to another release running. Follow it with `archon status`, then
  run your update again.
- **"the updater this command followed (job …) stopped before it reported
  how the job ended"** The updater was killed before it could report. What
  the message says next comes from the pending update's record. While the
  record is still that job's: check `archon status`, and if the job is
  unfinished, resume it with the command the message names. That is the
  job's own resume, `archon update --yes` unless a pinned downgrade kept its
  updater, and then the kept copy
  (`<data>/update-worker/<version>/archon update --yes`): the installed older
  `archon` may not read the update's record. *"job …, an update to …, has
  replaced it since"*: another update, as one pinned to another release, took
  the job's place, so nothing of it is left to resume, and that update's
  resume is not offered as its own; follow the job named with `archon
  status`. *"the job has since finished"*: no resume is needed. *"its
  record is gone"*: nothing is pending; run the command again if you still
  need the update. *"the pending update's record could not be read"*: the
  message says why. If it names a kept updater, run
  `<kept updater> --json status` using the path in the message. Resume with
  that updater only if `update.id` matches the job in the message and
  `update.phase` is present with a value other than `done`.
- **"… is not the private receipt a command made for this updater"** The
  file the command made for its updater's report was replaced, so the
  updater left it unwritten. The command then says its updater stopped
  before recording a result; `archon status` shows how the job ended.
- **"the running updater did not record its job within 30s"** The update
  running was started by an older release's `archon`, which does not
  publish its job for another command to follow. Follow it with `archon
  status` until it ends, then run `archon update --yes` if you still need to.
- **"… already exists and holds no updater kept for this Archon"** A
  downgrade keeps its updater in `update-worker/<version>/` in the data
  directory, and that directory holds something it did not put there, such
  as an installation. Move it away, then downgrade again. A downgrade that
  was interrupted while it made the directory leaves nothing to move: the
  next one clears what it left and makes it again.
- **"… is where a downgrade prepares the directory of its kept updater, and
  it holds something else"** `update-worker/claim` in the data directory
  holds something a downgrade never puts there, such as an installation, and
  nothing in it is touched. Move it elsewhere, or, when Archon is installed
  there, install Archon elsewhere; then downgrade again. What an interrupted
  downgrade left there, an empty directory or one with only its `kept-for`
  file, needs nothing: the next downgrade clears it.
- **"… is not a directory of its own, so no updater is kept in it"**
  `update-worker` in the data directory is a link or a file. Remove it, then
  downgrade again.
- **"Archon is installed in …, where this update keeps its updater"** Archon
  is installed under `update-worker/` in its own data directory, the place a
  downgrade keeps its updater. Install Archon elsewhere, then downgrade it.
- **"was kept to finish the update of the Archon whose data is in …"** The
  kept updater of a downgrade ran with another `ARCHON_DATA_DIR`. Run it
  again with the paths of the instance it names.
- **"archond kept refusing to replace the orchestrator"** archond's Aether
  link stayed down for two minutes after the handover. Check `archon status`
  for the link, then run `archon update --yes`.
- **"predates restart controls"** archond is an earlier build on the same
  protocol. Let its pending restart finish or give up, or stop it with
  `archon daemon stop`.
